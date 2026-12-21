//! Client side of the IPC: connect (starting the daemon if needed),
//! handshake, and one call per request.

use std::fs::OpenOptions;
use std::time::{Duration, Instant};

use qracer_core::protocol::{
    HandshakeAction, Hello, HelloReply, MAX_FRAME_BYTES, PROTOCOL_VERSION, Request, Response,
    handshake_action,
};
use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};
use tokio::io::{BufReader, ReadHalf, WriteHalf};

use crate::frame::{read_frame, write_frame};
use crate::home::Home;
use crate::spawn::spawn_detached;
use crate::transport::{self, Stream};

/// How long to wait for a freshly started daemon to accept connections.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// A daemon started this long ago that neither listens nor holds the lock
/// has exited (for example because a lock probe of this client took the
/// lock at the moment it tried to): start another one.
const RESPAWN_AFTER: Duration = Duration::from_secs(1);
/// How long a connected daemon may take to answer `hello`.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Default longest wait for the answer to one request. Every request is
/// bounded inside the daemon by its adapter's timeouts, so this only ends
/// a wait on a daemon that stopped answering. `QRACER_CLIENT_TIMEOUT_SECS`
/// raises it for adapters configured with very long timeouts.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub const CLIENT_TIMEOUT_ENV: &str = "QRACER_CLIENT_TIMEOUT_SECS";
/// How long to wait for a daemon to exit after `shutdown`.
const STOP_TIMEOUT: Duration = Duration::from_secs(40);
/// Longest wait for a daemon that is shutting down (it keeps the lock while
/// it drains requests and cleans up sessions) plus starting a new one.
const RESTART_TIMEOUT: Duration = Duration::from_secs(50);

pub struct Client {
    reader: BufReader<ReadHalf<Stream>>,
    writer: WriteHalf<Stream>,
    next_id: u64,
    hello: HelloReply,
    response_timeout: Duration,
}

/// The longest wait for one response (see [`RESPONSE_TIMEOUT`]).
fn response_timeout() -> Duration {
    std::env::var(CLIENT_TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map_or(RESPONSE_TIMEOUT, Duration::from_secs)
}

fn unavailable(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::DaemonUnavailable, message)
}

impl Client {
    async fn open(stream: Stream, client_version: &str) -> Result<Self> {
        let (read_half, writer) = tokio::io::split(stream);
        let mut client = Client {
            reader: BufReader::new(read_half),
            writer,
            next_id: 1,
            hello: HelloReply {
                daemon_version: String::new(),
                protocol: 0,
                pid: 0,
                sessions: 0,
                sandboxes: 0,
            },
            response_timeout: response_timeout(),
        };
        let reply = client
            .call_within(
                HELLO_TIMEOUT,
                "hello",
                json!(Hello {
                    client_version: client_version.to_owned(),
                    protocol: PROTOCOL_VERSION,
                }),
            )
            .await?;
        client.hello = serde_json::from_value(reply)
            .map_err(|e| unavailable(format!("bad hello reply: {e}")))?;
        Ok(client)
    }

    /// Connects to a running daemon without starting one. `Ok(None)` if none
    /// runs, including a daemon that closes the connection before answering
    /// `hello` because it is shutting down.
    pub async fn connect_existing(home: &Home, client_version: &str) -> Result<Option<Self>> {
        match transport::try_connect(home).await {
            Ok(Some(stream)) => match Client::open(stream, client_version).await {
                Ok(client) => Ok(Some(client)),
                Err(error) if error.code == ErrorCode::DaemonUnavailable => {
                    tracing::debug!(%error, "daemon closed the connection during hello");
                    Ok(None)
                }
                Err(error) => Err(error),
            },
            Ok(None) => Ok(None),
            Err(error) => Err(unavailable(format!("cannot reach the daemon: {error}"))),
        }
    }

    /// Connects, starting the daemon if needed, and restarts a daemon of
    /// another version when it has no open session.
    pub async fn connect(home: &Home, client_version: &str) -> Result<Self> {
        let mut client = match Client::connect_existing(home, client_version).await? {
            Some(client) => client,
            None => start_and_connect(home, client_version).await?,
        };
        match handshake_action(client_version, &client.hello) {
            HandshakeAction::Proceed => Ok(client),
            HandshakeAction::Refuse => Err(version_mismatch(client_version, &client.hello)),
            HandshakeAction::Restart => {
                tracing::info!(
                    daemon = client.hello.daemon_version,
                    "restarting daemon of another version"
                );
                client.call("shutdown", json!({})).await?;
                drop(client);
                wait_for_exit(home, STOP_TIMEOUT).await?;
                let client = start_and_connect(home, client_version).await?;
                match handshake_action(client_version, &client.hello) {
                    HandshakeAction::Proceed => Ok(client),
                    _ => Err(version_mismatch(client_version, &client.hello)),
                }
            }
        }
    }

    pub fn hello(&self) -> &HelloReply {
        &self.hello
    }

    /// Sends one request and waits for its response.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.call_within(self.response_timeout, method, params)
            .await
    }

    /// Like [`Self::call`], waiting at most `limit` for the response.
    async fn call_within(&mut self, limit: Duration, method: &str, params: Value) -> Result<Value> {
        let request_id = params["request_id"].clone();
        let session = params["session"].clone();
        let mut error = match tokio::time::timeout(limit, self.exchange(method, params)).await {
            Ok(Ok(result)) => return result,
            Ok(Err(error)) => error,
            Err(_) => Error::new(
                ErrorCode::Timeout,
                format!(
                    "the daemon did not answer {method} within {}s; it may still be working on \
                     it (see its log, or `qracer daemon status`)",
                    limit.as_secs()
                ),
            )
            .with_details(json!({"reason": "daemon_not_answering", "method": method})),
        };
        if matches!(method, "act" | "act_batch") {
            if !error.details.is_object() {
                error.details = json!({"adapter_details": error.details});
            }
            error.details["action_dispatched"] = Value::Null;
            error.details["phase"] = json!("request_response_unknown");
            error.details["retry"] = json!("observe_only");
            error.details["request_id"] = request_id;
            error.details["session"] = session;
        }
        Err(error)
    }

    async fn exchange(&mut self, method: &str, params: Value) -> Result<Result<Value>> {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request {
            id,
            method: method.to_owned(),
            params,
        };
        write_frame(&mut self.writer, &request).await?;
        let line = read_frame(&mut self.reader, MAX_FRAME_BYTES)
            .await?
            .ok_or_else(|| unavailable("the daemon closed the connection"))?;
        let response: Response = serde_json::from_slice(&line)
            .map_err(|e| unavailable(format!("bad response from the daemon: {e}")))?;
        if response.id != id && response.id != 0 {
            return Err(unavailable(format!(
                "response id {} does not match request id {id}",
                response.id
            )));
        }
        Ok(response.into_result())
    }
}

fn version_mismatch(client_version: &str, hello: &HelloReply) -> Error {
    let package = |v: &str| v.split_whitespace().next().unwrap_or_default().to_owned();
    let same_package = hello.protocol == PROTOCOL_VERSION
        && package(&hello.daemon_version) == package(client_version);
    let reason = if same_package {
        "build_mismatch"
    } else {
        "version_mismatch"
    };
    let what = if same_package {
        "another build of the same version, which may lack commands of this client"
    } else {
        "another version"
    };
    Error::new(
        ErrorCode::VersionMismatch,
        format!(
            "the running daemon is {} (protocol {}), {what}, and has {} open session(s); this client is {client_version} (protocol {PROTOCOL_VERSION}). The sessions are left running: clean them up with the qracer that opened them, or run `qracer daemon stop` (cleans up every session), then retry",
            hello.daemon_version, hello.protocol, hello.sessions
        ),
    )
    .with_details(json!({
        "reason": reason,
        "daemon": hello,
        "client_version": client_version,
    }))
}

/// Starts a daemon and connects to it. A daemon that is shutting down keeps
/// the lock while it drains, so a daemon started meanwhile exits at once;
/// whenever nothing listens and the lock is free, a new one is started.
async fn start_and_connect(home: &Home, client_version: &str) -> Result<Client> {
    let started = Instant::now();
    let mut last_spawn: Option<Instant> = None;
    // When the current start began: a respawn after a vanished daemon keeps
    // it, a start after a daemon that held the lock resets it.
    let mut start_began: Option<Instant> = None;
    // Whether the lock was seen held since the last start: the daemon that
    // held it (ours or one shutting down) is gone once it is free again.
    let mut held_since_spawn = false;
    let mut delay = Duration::from_millis(10);
    loop {
        if let Some(client) = Client::connect_existing(home, client_version).await? {
            return Ok(client);
        }
        let held = lock_held(home);
        held_since_spawn |= held;
        let vanished = last_spawn.is_some_and(|t| t.elapsed() >= RESPAWN_AFTER);
        if !held && (last_spawn.is_none() || held_since_spawn || vanished) {
            spawn_detached(home)
                .map_err(|e| unavailable(format!("cannot start the daemon: {e}")))?;
            let now = Instant::now();
            if start_began.is_none() || held_since_spawn {
                start_began = Some(now);
            }
            last_spawn = Some(now);
            held_since_spawn = false;
        }
        let starting_too_long = !held && start_began.is_some_and(|t| t.elapsed() >= START_TIMEOUT);
        if starting_too_long || started.elapsed() >= RESTART_TIMEOUT {
            return Err(unavailable(format!(
                "the daemon did not start within {}s; see {}",
                started.elapsed().as_secs(),
                home.log_path().display()
            )));
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_millis(200));
    }
}

/// Waits until no daemon holds the lock of `home`.
pub async fn wait_for_exit(home: &Home, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if !lock_held(home) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(unavailable(format!(
                "the daemon did not exit within {}s",
                timeout.as_secs()
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Whether some process holds `run/daemon.lock`.
pub fn lock_held(home: &Home) -> bool {
    let Ok(file) = OpenOptions::new().write(true).open(home.lock_path()) else {
        return false;
    };
    match crate::lock::try_lock(&file) {
        Ok(true) => {
            crate::lock::unlock(&file);
            false
        }
        Ok(false) | Err(_) => true,
    }
}

/// Stops the daemon of `home` if it runs. Returns its PID if it was running.
pub async fn stop(home: &Home, client_version: &str) -> Result<Option<u32>> {
    let Some(mut client) = Client::connect_existing(home, client_version).await? else {
        return Ok(None);
    };
    let pid = client.hello.pid;
    client.call("shutdown", json!({})).await?;
    drop(client);
    let deadline = Instant::now() + STOP_TIMEOUT;
    wait_for_exit(home, STOP_TIMEOUT).await?;
    // The lock goes before the process: wait for the process too, so a
    // stopped daemon is gone when this returns.
    while process_alive(pid) {
        if Instant::now() >= deadline {
            return Err(unavailable(format!(
                "the daemon (pid {pid}) released its lock but did not exit within {}s",
                STOP_TIMEOUT.as_secs()
            )));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(Some(pid))
}

/// Whether a process with this pid exists.
#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Whether a process with this pid runs (has not exited).
#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};
    // SAFETY: plain OpenProcess; the handle is closed below.
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return false;
    }
    // SAFETY: a process handle with SYNCHRONIZE access, closed once.
    unsafe {
        let running = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
        CloseHandle(handle);
        running
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn explicit_remote_act_error_keeps_its_original_meaning() {
        let (local, remote) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(Box::new(local) as Stream);
        let mut client = Client {
            reader: BufReader::new(reader),
            writer,
            next_id: 1,
            hello: HelloReply {
                daemon_version: "test".into(),
                protocol: PROTOCOL_VERSION,
                pid: 1,
                sessions: 1,
                sandboxes: 0,
            },
            response_timeout: Duration::from_secs(1),
        };
        let original = Error::invalid_args("explicit decode refusal");
        let returned = original.clone();
        let receiver = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(remote);
            let mut read = BufReader::new(read);
            let received = read_frame(&mut read, MAX_FRAME_BYTES)
                .await
                .unwrap()
                .unwrap();
            let request: Request = serde_json::from_slice(&received).unwrap();
            write_frame(&mut write, &Response::failure(request.id, returned))
                .await
                .unwrap();
        });
        let error = client
            .call("act", json!({"request_id": "one-send"}))
            .await
            .unwrap_err();
        receiver.await.unwrap();
        assert_eq!(error, original);
    }

    #[tokio::test]
    async fn an_action_response_lost_after_writing_is_unknown_and_observe_only() {
        let (local, remote) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(Box::new(local) as Stream);
        let mut client = Client {
            reader: BufReader::new(reader),
            writer,
            next_id: 1,
            hello: HelloReply {
                daemon_version: "test".into(),
                protocol: PROTOCOL_VERSION,
                pid: 1,
                sessions: 1,
                sandboxes: 0,
            },
            response_timeout: Duration::from_secs(1),
        };
        let receiver = tokio::spawn(async move {
            let mut remote = BufReader::new(remote);
            let received = read_frame(&mut remote, MAX_FRAME_BYTES)
                .await
                .unwrap()
                .unwrap();
            let request: Request = serde_json::from_slice(&received).unwrap();
            assert_eq!(request.method, "act");
        });
        let error = client
            .call(
                "act",
                json!({"session": "test-session", "request_id": "one-send"}),
            )
            .await
            .unwrap_err();
        receiver.await.unwrap();
        assert_eq!(error.code, ErrorCode::DaemonUnavailable);
        assert!(error.details["action_dispatched"].is_null());
        assert_eq!(error.details["retry"], "observe_only");
        assert_eq!(error.details["request_id"], "one-send");
    }

    #[tokio::test]
    async fn a_batch_response_lost_after_writing_is_unknown_and_observe_only() {
        let (local, remote) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(Box::new(local) as Stream);
        let mut client = Client {
            reader: BufReader::new(reader),
            writer,
            next_id: 1,
            hello: HelloReply {
                daemon_version: "test".into(),
                protocol: PROTOCOL_VERSION,
                pid: 1,
                sessions: 1,
                sandboxes: 0,
            },
            response_timeout: Duration::from_secs(1),
        };
        let receiver = tokio::spawn(async move {
            let mut remote = BufReader::new(remote);
            read_frame(&mut remote, MAX_FRAME_BYTES)
                .await
                .unwrap()
                .unwrap();
        });
        let error = client
            .call(
                "act_batch",
                json!({"session": "test-session", "request_id": "one-batch"}),
            )
            .await
            .unwrap_err();
        receiver.await.unwrap();
        assert!(error.details["action_dispatched"].is_null());
        assert_eq!(error.details["phase"], "request_response_unknown");
        assert_eq!(error.details["retry"], "observe_only");
        assert_eq!(error.details["request_id"], "one-batch");
    }

    #[test]
    fn a_mismatch_says_whether_only_the_build_differs() {
        let mut hello = HelloReply {
            daemon_version: "0.1.0".into(),
            protocol: PROTOCOL_VERSION,
            pid: 1,
            sessions: 1,
            sandboxes: 0,
        };
        let client = "0.1.0 (19a1e2a 2026-12-08)";
        assert_eq!(handshake_action(client, &hello), HandshakeAction::Refuse);
        let build = version_mismatch(client, &hello);
        assert_eq!(build.code, ErrorCode::VersionMismatch);
        assert_eq!(build.details["reason"], "build_mismatch");
        assert!(build.message.contains("qracer daemon stop"));
        hello.daemon_version = "0.2.0".into();
        assert_eq!(
            version_mismatch(client, &hello).details["reason"],
            "version_mismatch"
        );
        hello.sessions = 0;
        assert_eq!(handshake_action(client, &hello), HandshakeAction::Restart);
    }

    #[tokio::test]
    async fn connection_closed_during_hello_counts_as_no_daemon() {
        let temp = tempfile::Builder::new().prefix("qc").tempdir().unwrap();
        let home = Home::new(temp.path());
        home.ensure_dirs().unwrap();
        // A daemon that is shutting down: it accepts and closes at once.
        let listener = tokio::net::UnixListener::bind(home.socket_path()).unwrap();
        let closer = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                drop(stream);
            }
        });
        let client = Client::connect_existing(&home, "test").await.unwrap();
        assert!(client.is_none());
        closer.abort();
    }
}
