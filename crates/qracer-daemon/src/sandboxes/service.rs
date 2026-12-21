//! Programs of a sandbox: building their command lines (no shell, a
//! cleared environment), running setup steps to completion, and supervising
//! services and the managed app as process trees with readiness probes.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use qracer_core::profile::{GracefulShutdown, ReadyKind, ReadySpec, TemplateContext};
use qracer_core::{Error, ErrorCode, Result};
use qracer_process::{ProcessTree, StopSignal, base_env};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

use super::isolation::IsolationPlan;

/// How much of a log an error carries.
pub const LOG_TAIL_BYTES: u64 = 4096;
/// How long a service without a ready probe must stay up to count as started.
const SETTLE: Duration = Duration::from_millis(300);

/// A program ready to start: argv with any isolation wrapper, working
/// directory and the whole environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandLine {
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
}

/// What every command line of one profile starts from.
#[derive(Debug, Clone, Default)]
pub struct CommandBase {
    pub inherit_env: Vec<String>,
    pub allow_path_lookup: bool,
}

impl CommandBase {
    /// Renders `argv`, `cwd` (the workspace when not given) and `env`. The environment is the platform's
    /// base variables, then `inherit_env` from the daemon's, then the
    /// isolation variables (when `isolation` is given), then `env`.
    pub fn line(
        &self,
        ctx: &TemplateContext,
        argv: &[String],
        cwd: Option<&str>,
        env: &BTreeMap<String, String>,
        isolation: Option<&IsolationPlan>,
    ) -> Result<CommandLine> {
        let mut argv = ctx.render_all(argv)?;
        let mut vars: Vec<(String, String)> =
            base_env(cfg!(windows), |name| std::env::var_os(name))
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value.to_string_lossy().into_owned()))
                .collect();
        for name in &self.inherit_env {
            if let Some(value) = std::env::var_os(name) {
                set(&mut vars, name, &value.to_string_lossy());
            }
        }
        if let Some(plan) = isolation {
            for (name, value) in &plan.env {
                set(&mut vars, name, value);
            }
        }
        for (name, value) in ctx.render_map(env)? {
            set(&mut vars, &name, &value);
        }
        argv[0] = self.program(&argv[0], &vars)?;
        if let Some(plan) = isolation.filter(|plan| !plan.wrapper.is_empty()) {
            let mut wrapped = plan.wrapper.clone();
            wrapped.append(&mut argv);
            argv = wrapped;
        }
        Ok(CommandLine {
            argv,
            cwd: working_dir(ctx, cwd)?,
            env: vars,
        })
    }

    fn program(&self, program: &str, env: &[(String, String)]) -> Result<String> {
        let refuse = |why: &str| {
            Error::invalid_args(format!("program {program:?} {why}"))
                .with_details(json!({"reason": "program_not_found", "program": program}))
        };
        if Path::new(program)
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(refuse("must not contain .."));
        }
        if Path::new(program).is_absolute() {
            return Ok(program.to_owned());
        }
        if !self.allow_path_lookup || program.contains(['/', '\\']) {
            return Err(refuse("is not an absolute path"));
        }
        let path = env
            .iter()
            .find(|(name, _)| name == "PATH")
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default();
        std::env::split_paths(&path)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.is_file())
            .map(|found| found.display().to_string())
            .ok_or_else(|| refuse("is not in PATH"))
    }
}

fn set(vars: &mut Vec<(String, String)>, name: &str, value: &str) {
    vars.retain(|(existing, _)| existing != name);
    vars.push((name.to_owned(), value.to_owned()));
}

/// Opens `log`, in a directory the sandbox's programs can write in, to
/// append to it (`append`) or to read it, never through a link: the
/// directory must be a real directory and the log a regular file opened
/// without following a link (Unix `O_NOFOLLOW`; elsewhere checked first).
pub fn open_log(log: &Path, append: bool) -> std::io::Result<std::fs::File> {
    if let Some(dir) = log.parent() {
        crate::private::existing_dir(&std::fs::symlink_metadata(dir)?, dir)?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(log)
        && !meta.file_type().is_file()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", log.display()),
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    if append {
        options.create(true).append(true);
    } else {
        options.read(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(log)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", log.display()),
        ));
    }
    Ok(file)
}

impl CommandLine {
    pub fn command(&self, log: &Path) -> Result<Command> {
        let file = open_log(log, true).map_err(|e| {
            failed(
                format!("cannot open {}: {e}", log.display()),
                json!({"reason": "log_unusable", "log": log}),
            )
        })?;
        let err = file
            .try_clone()
            .map_err(|e| failed(format!("cannot open {}: {e}", log.display()), json!({})))?;
        let mut command = Command::new(&self.argv[0]);
        command
            .args(&self.argv[1..])
            .env_clear()
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::from(file))
            .stderr(Stdio::from(err))
            .kill_on_drop(true);
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        ProcessTree::configure(&mut command);
        Ok(command)
    }
}

/// The directory a command runs in: `cwd` rendered, relative to the
/// workspace unless absolute; the workspace when not given.
pub fn working_dir(ctx: &TemplateContext, cwd: Option<&str>) -> Result<Option<PathBuf>> {
    let workspace = ctx.get("workspace").map(PathBuf::from);
    Ok(match cwd {
        Some(cwd) => {
            let dir = PathBuf::from(ctx.render(cwd)?);
            match &workspace {
                Some(workspace) if dir.is_relative() => Some(workspace.join(dir)),
                _ => Some(dir),
            }
        }
        None => workspace,
    })
}

pub fn failed(message: String, details: serde_json::Value) -> Error {
    let mut error = Error::new(ErrorCode::SandboxFailed, message);
    if details.is_object() {
        error.details = details;
    }
    error
}

fn redact_vm_service_tokens(text: &str) -> String {
    use std::sync::OnceLock;
    static VM_SERVICE_URI: OnceLock<regex::Regex> = OnceLock::new();
    let re = VM_SERVICE_URI.get_or_init(|| {
        regex::Regex::new(
            r#"(?P<prefix>(?:https?|wss?)://(?:127\.0\.0\.1|localhost|\[::1\]):\d{1,5}/)(?P<token>(?:[A-Za-z0-9_-]+=|[A-Za-z0-9_-]{8,})=?)(?P<suffix>/(?:ws/?)?(?:\s|$|['"\)\],;]))"#,
        )
        .expect("valid VM service redaction regex")
    });
    re.replace_all(text, "${prefix}[redacted]${suffix}")
        .into_owned()
}

/// Extra lookbehind read before the final [`LOG_TAIL_BYTES`] so loopback URIs
/// crossing the 4 KiB boundary still match before truncation.
const LOG_TAIL_LOOKBEHIND: u64 = 512;

/// The last [`LOG_TAIL_BYTES`] of `log`, lossily decoded with loopback
/// Dart VM Service tokens redacted even across the 4 KiB boundary.
pub fn log_tail(log: &Path) -> String {
    let Ok(mut file) = open_log(log, false) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let margin_start = len.saturating_sub(LOG_TAIL_BYTES + LOG_TAIL_LOOKBEHIND);
    let _ = file.seek(SeekFrom::Start(margin_start));
    let mut bytes = Vec::new();
    let _ = file.read_to_end(&mut bytes);
    let slice = if margin_start > 0 {
        match bytes.iter().position(|&b| b == b'\n') {
            Some(nl) => &bytes[nl + 1..],
            None => &bytes[..],
        }
    } else {
        &bytes[..]
    };
    let redacted = redact_vm_service_tokens(&String::from_utf8_lossy(slice));
    let limit = LOG_TAIL_BYTES as usize;
    if redacted.len() <= limit {
        return redacted;
    }
    let mut cut = redacted.len() - limit;
    while !redacted.is_char_boundary(cut) {
        cut += 1;
    }
    if let Some(rel_nl) = redacted[cut..].find('\n') {
        cut += rel_nl + 1;
    }
    redacted[cut..].to_owned()
}

/// Runs `line` to completion within `limit`, output appended to `log`.
/// `started` gets the pid once the process leads its own group. The whole
/// process tree is ended when it finishes or times out.
pub async fn run_once(
    line: &CommandLine,
    log: &Path,
    limit: Duration,
    step: &str,
    started: impl FnOnce(u32),
) -> Result<()> {
    let mut command = line.command(log)?;
    let mut child = command.spawn().map_err(|e| {
        failed(
            format!("{step}: cannot start {}: {e}", line.argv[0]),
            json!({"reason": "start_failed", "step": step}),
        )
    })?;
    let mut tree = ProcessTree::adopt(&mut child).map_err(|e| {
        failed(
            format!("{step}: cannot contain {}: {e}", line.argv[0]),
            json!({"reason": "start_failed", "step": step}),
        )
    })?;
    if let Some(pid) = child.id() {
        started(pid);
    }
    let outcome = tokio::time::timeout(limit, child.wait()).await;
    tree.terminate(&mut child).await;
    let details = |reason: &str, code: Option<i32>| json!({"reason": reason, "step": step, "exit_code": code, "log": log, "log_tail": log_tail(log)});
    match outcome {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(failed(
            format!("{step} exited with {status}"),
            details("exited", status.code()),
        )),
        Ok(Err(e)) => Err(failed(
            format!("{step}: wait failed: {e}"),
            details("wait_failed", None),
        )),
        Err(_) => Err(failed(
            format!("{step} did not finish within {} s", limit.as_secs()),
            details("timeout", None),
        )),
    }
}

/// A probe that tells when a service is ready, rendered.
#[derive(Debug, Clone)]
pub enum Probe {
    Tcp(String),
    Http {
        url: String,
        expect_status: Vec<u16>,
    },
    File(PathBuf),
    Command(CommandLine),
}

impl Probe {
    pub fn render(
        spec: &ReadySpec,
        ctx: &TemplateContext,
        command: impl FnOnce(&[String]) -> Result<CommandLine>,
    ) -> Result<Probe> {
        let missing = || Error::invalid_args("ready probe without its target");
        Ok(match spec.kind {
            ReadyKind::Tcp => Probe::Tcp(ctx.render(spec.address.as_deref().ok_or_else(missing)?)?),
            ReadyKind::Http => Probe::Http {
                url: ctx.render(spec.url.as_deref().ok_or_else(missing)?)?,
                expect_status: spec.expect_status.clone(),
            },
            ReadyKind::File => Probe::File(PathBuf::from(
                ctx.render(spec.path.as_deref().ok_or_else(missing)?)?,
            )),
            ReadyKind::Command => Probe::Command(command(&spec.command)?),
        })
    }

    async fn check(&self, log: &Path, limit: Duration) -> bool {
        match self {
            Probe::Tcp(address) => {
                let Ok(address) = address.parse::<SocketAddr>() else {
                    return false;
                };
                matches!(
                    tokio::time::timeout(limit, tokio::net::TcpStream::connect(address)).await,
                    Ok(Ok(_))
                )
            }
            Probe::Http { url, expect_status } => http_status(url, limit)
                .await
                .is_ok_and(|status| status_matches(status, expect_status)),
            Probe::File(path) => path.exists(),
            Probe::Command(line) => run_once(line, log, limit, "ready probe", |_| {})
                .await
                .is_ok(),
        }
    }
}

pub fn status_matches(status: u16, expected: &[u16]) -> bool {
    if expected.is_empty() {
        (200..300).contains(&status)
    } else {
        expected.contains(&status)
    }
}

/// The status of `GET url`, an `http://` URL on a loopback host.
pub async fn http_status(url: &str, limit: Duration) -> std::result::Result<u16, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("{url:?} is not an http:// URL"))?;
    let (authority, path) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.ends_with(']') || authority.starts_with('[') => (
            host.trim_start_matches('[').trim_end_matches(']'),
            port.parse::<u16>()
                .map_err(|_| format!("bad port in {url:?}"))?,
        ),
        _ => (authority.trim_start_matches('[').trim_end_matches(']'), 80),
    };
    let ip: IpAddr = if host == "localhost" {
        IpAddr::from([127, 0, 0, 1])
    } else {
        host.parse()
            .map_err(|_| format!("{host:?} is not a loopback address"))?
    };
    if !ip.is_loopback() {
        return Err(format!("{host} is not a loopback address"));
    }
    let exchange = async {
        let mut stream = tokio::net::TcpStream::connect(SocketAddr::new(ip, port))
            .await
            .map_err(|e| e.to_string())?;
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nUser-Agent: qracer\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        let mut head = Vec::new();
        let mut buffer = [0u8; 512];
        while !head.contains(&b'\n') && head.len() < 4096 {
            let read = stream.read(&mut buffer).await.map_err(|e| e.to_string())?;
            if read == 0 {
                break;
            }
            head.extend_from_slice(&buffer[..read]);
        }
        let line = String::from_utf8_lossy(&head);
        line.split_whitespace()
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| "no HTTP status line".to_owned())
    };
    tokio::time::timeout(limit, exchange)
        .await
        .map_err(|_| "timed out".to_owned())?
}

/// A running service or managed app: its process tree, log and how to stop it.
pub struct ManagedProcess {
    pub id: String,
    pub role: String,
    pub pid: u32,
    pub log: PathBuf,
    child: Child,
    tree: ProcessTree,
    signal: StopSignal,
    grace: Duration,
    exit_code: Option<Option<i32>>,
    pub ready: bool,
}

impl ManagedProcess {
    pub fn spawn(
        id: &str,
        role: &str,
        line: &CommandLine,
        log: &Path,
        shutdown: &GracefulShutdown,
    ) -> Result<ManagedProcess> {
        let step = owned_role(role, id);
        let mut command = line.command(log)?;
        let mut child = command.spawn().map_err(|e| {
            failed(
                format!("{step}: cannot start {}: {e}", line.argv[0]),
                json!({"reason": "start_failed", "step": step, "log": log}),
            )
        })?;
        let tree = ProcessTree::adopt(&mut child).map_err(|e| {
            failed(
                format!("{step}: cannot contain {}: {e}", line.argv[0]),
                json!({"reason": "start_failed", "step": step}),
            )
        })?;
        let pid = child.id().unwrap_or_default();
        Ok(ManagedProcess {
            id: id.to_owned(),
            role: role.to_owned(),
            pid,
            log: log.to_path_buf(),
            child,
            tree,
            signal: StopSignal::parse(&shutdown.signal).unwrap_or_default(),
            grace: Duration::from_millis(shutdown.timeout_ms),
            exit_code: None,
            ready: false,
        })
    }

    /// `service:<id>` or `app`, as `run/owned.json` records it.
    pub fn owned_role(&self) -> String {
        owned_role(&self.role, &self.id)
    }

    /// `Some(code)` once the process exited.
    pub fn exited(&mut self) -> Option<Option<i32>> {
        if self.exit_code.is_none()
            && let Ok(Some(status)) = self.child.try_wait()
        {
            self.exit_code = Some(status.code());
        }
        self.exit_code
    }

    /// Waits until `probe` passes, or for [`SETTLE`] without one. Fails
    /// when the process exits first (with the end of its log) or the time is up.
    pub async fn wait_ready(
        &mut self,
        probe: Option<&Probe>,
        timeout: Duration,
        interval: Duration,
    ) -> Result<()> {
        let started = Instant::now();
        let deadline = started + timeout;
        let step = self.owned_role();
        loop {
            if let Some(code) = self.exited() {
                return Err(failed(
                    format!("{step} exited before it was ready (exit code {code:?})"),
                    json!({"reason": "exited_early", "step": step, "exit_code": code, "log": self.log, "log_tail": log_tail(&self.log)}),
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let passed = match probe {
                None => started.elapsed() >= SETTLE && Instant::now() <= deadline,
                Some(probe) => {
                    if remaining.is_zero() {
                        false
                    } else {
                        let check_limit = interval.max(Duration::from_millis(500)).min(remaining);
                        probe.check(&self.log, check_limit).await && Instant::now() <= deadline
                    }
                }
            };
            if passed {
                if let Some(code) = self.exited() {
                    return Err(failed(
                        format!("{step} exited right after starting (exit code {code:?})"),
                        json!({"reason": "exited_early", "step": step, "exit_code": code, "log": self.log, "log_tail": log_tail(&self.log)}),
                    ));
                }
                self.ready = probe.is_some();
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(failed(
                    format!("{step} was not ready within {} ms", timeout.as_millis()),
                    json!({"reason": "ready_timeout", "step": step, "log": self.log, "log_tail": log_tail(&self.log)}),
                ));
            }
            let sleep_for = match probe {
                None => Duration::from_millis(50),
                Some(_) => interval,
            }
            .min(remaining);
            tokio::time::sleep(sleep_for).await;
        }
    }

    /// The polite signal to the whole tree, up to its grace, then SIGKILL.
    pub async fn stop(&mut self) {
        self.tree
            .terminate_within(&mut self.child, self.signal, self.grace)
            .await;
        if self.exit_code.is_none() {
            self.exit_code = Some(None);
        }
    }

    pub fn status(&mut self) -> qracer_core::sandbox::ProcessStatus {
        let exited = self.exited();
        qracer_core::sandbox::ProcessStatus {
            id: self.id.clone(),
            role: self.role.clone(),
            pid: Some(self.pid),
            status: match (exited, self.ready) {
                (Some(_), _) => "exited",
                (None, true) => "ready",
                (None, false) => "running",
            }
            .into(),
            exit_code: exited.flatten(),
            log: self.log.clone(),
        }
    }
}

pub fn owned_role(role: &str, id: &str) -> String {
    if role == "app" {
        "app".into()
    } else {
        format!("{role}:{id}")
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn ctx() -> TemplateContext {
        TemplateContext::new().with("workspace", "/w")
    }

    #[test]
    fn command_lines_get_a_cleared_environment_and_the_wrapper() {
        let base = CommandBase {
            inherit_env: vec!["PATH".into()],
            allow_path_lookup: false,
        };
        let plan = IsolationPlan {
            env: vec![("HOME".into(), "/s/home".into())],
            wrapper: vec!["/usr/bin/sandbox-exec".into(), "-f".into(), "/s/sb".into()],
            ..IsolationPlan::default()
        };
        let env = BTreeMap::from([("HOME".to_owned(), "${workspace}/h".to_owned())]);
        let line = base
            .line(
                &ctx(),
                &["/bin/echo".into(), "${workspace}".into()],
                Some("${workspace}"),
                &env,
                Some(&plan),
            )
            .unwrap();
        assert_eq!(
            line.argv,
            ["/usr/bin/sandbox-exec", "-f", "/s/sb", "/bin/echo", "/w"]
        );
        assert_eq!(line.cwd.as_deref(), Some(Path::new("/w")));
        let relative = base
            .line(&ctx(), &["/bin/echo".into()], Some("tools"), &env, None)
            .unwrap();
        assert_eq!(relative.cwd.as_deref(), Some(Path::new("/w/tools")));
        assert!(
            line.env.contains(&("HOME".into(), "/w/h".into())),
            "{:?}",
            line.env
        );
        assert!(
            line.env
                .iter()
                .all(|(name, _)| name == "PATH" || name == "HOME"),
            "{:?}",
            line.env
        );
        let error = base
            .line(&ctx(), &["echo".into()], None, &BTreeMap::new(), None)
            .unwrap_err();
        assert_eq!(error.details["reason"], "program_not_found");
        let found = CommandBase {
            allow_path_lookup: true,
            ..base
        }
        .line(&ctx(), &["sh".into()], None, &BTreeMap::new(), None)
        .unwrap();
        assert!(Path::new(&found.argv[0]).is_absolute());
    }

    /// Harm if it fails: a service that crashes on start is reported as
    /// started, and the agent tests against nothing.
    #[tokio::test]
    async fn a_service_that_exits_early_fails_with_the_end_of_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("api.log");
        let line = CommandLine {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "echo missing setting API_KEY; exit 3".into(),
            ],
            cwd: None,
            env: Vec::new(),
        };
        let mut process =
            ManagedProcess::spawn("api", "service", &line, &log, &GracefulShutdown::default())
                .unwrap();
        let probe = Probe::Tcp("127.0.0.1:9".into());
        let error = process
            .wait_ready(
                Some(&probe),
                Duration::from_secs(10),
                Duration::from_millis(50),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::SandboxFailed);
        assert_eq!(error.details["reason"], "exited_early");
        assert_eq!(error.details["exit_code"], 3);
        assert!(
            error.details["log_tail"]
                .as_str()
                .unwrap()
                .contains("missing setting API_KEY")
        );
        process.stop().await;
    }

    #[tokio::test]
    async fn http_probes_read_the_status_of_loopback_urls_only() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let mut stream = stream.unwrap();
                let mut buffer = [0u8; 1024];
                let _ = std::io::Read::read(&mut stream, &mut buffer);
                let _ = std::io::Write::write_all(
                    &mut stream,
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                );
            }
        });
        let url = format!("http://127.0.0.1:{port}/health");
        assert_eq!(http_status(&url, Duration::from_secs(2)).await, Ok(503));
        assert_eq!(
            http_status(&format!("http://localhost:{port}/"), Duration::from_secs(2)).await,
            Ok(503)
        );
        assert!(
            http_status("http://192.0.2.1/", Duration::from_secs(1))
                .await
                .is_err()
        );
        assert!(
            http_status("https://127.0.0.1/", Duration::from_secs(1))
                .await
                .is_err()
        );
        assert!(!status_matches(503, &[]));
        assert!(status_matches(204, &[]));
        assert!(status_matches(401, &[200, 401]));
    }

    /// Harm if it fails: a setup step that leaves a link where a later log
    /// goes makes the daemon write that step's output into a file outside
    /// the sandbox.
    #[tokio::test]
    async fn logs_are_never_opened_through_links() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "keep\n").unwrap();
        let logs = dir.path().join("logs");
        std::fs::create_dir(&logs).unwrap();
        std::os::unix::fs::symlink(&outside, logs.join("service-api.log")).unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("linked-logs")).unwrap();
        let line = CommandLine {
            argv: vec!["/bin/sh".into(), "-c".into(), "echo written".into()],
            cwd: None,
            env: Vec::new(),
        };
        for log in [
            logs.join("service-api.log"),
            dir.path().join("linked-logs/outside.txt"),
        ] {
            let error = run_once(&line, &log, Duration::from_secs(5), "setup:next", |_| {})
                .await
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::SandboxFailed, "{}", log.display());
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep\n");
            assert_eq!(log_tail(&log), "", "{}", log.display());
        }
    }

    #[tokio::test]
    async fn run_once_reports_failures_and_timeouts() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("setup.log");
        let line = |script: &str| CommandLine {
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            cwd: None,
            env: Vec::new(),
        };
        run_once(
            &line("exit 0"),
            &log,
            Duration::from_secs(5),
            "setup:ok",
            |_| {},
        )
        .await
        .unwrap();
        let error = run_once(
            &line("echo boom; exit 2"),
            &log,
            Duration::from_secs(5),
            "setup:bad",
            |_| {},
        )
        .await
        .unwrap_err();
        assert_eq!(error.details["exit_code"], 2);
        assert!(error.details["log_tail"].as_str().unwrap().contains("boom"));
        let error = run_once(
            &line("/bin/sleep 30"),
            &log,
            Duration::from_millis(200),
            "setup:slow",
            |_| {},
        )
        .await
        .unwrap_err();
        assert_eq!(error.details["reason"], "timeout");
    }

    /// Harm if it fails: a ready probe that finishes after `timeout` still
    /// reports the service/app as ready instead of failing with `ready_timeout`.
    #[tokio::test]
    async fn wait_ready_rejects_slow_probe_that_finishes_past_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("app.log");
        let app_line = CommandLine {
            argv: vec!["/bin/sleep".into(), "30".into()],
            cwd: None,
            env: Vec::new(),
        };
        let mut process =
            ManagedProcess::spawn("app", "app", &app_line, &log, &GracefulShutdown::default())
                .unwrap();
        let slow_probe = Probe::Command(CommandLine {
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 0.25; exit 0".into()],
            cwd: None,
            env: Vec::new(),
        });
        let result = process
            .wait_ready(
                Some(&slow_probe),
                Duration::from_millis(100),
                Duration::from_millis(50),
            )
            .await;
        process.stop().await;
        let error = result.expect_err("probe finishing past deadline must time out");
        assert_eq!(error.details["reason"], "ready_timeout");
    }

    /// Harm if it fails: sandbox failure diagnostics (`log_tail`) leak live
    /// Dart VM Service authentication tokens into error payloads and logs.
    #[test]
    fn log_tail_redacts_vm_service_tokens_in_failure_excerpts() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("app.log");
        std::fs::write(
            &log,
            concat!(
                "The Dart VM service is listening on http://127.0.0.1:50500/FrffFKRQiFM=/\n",
                "Observatory ws://localhost:62291/lKosYCyuKXo=/ws ready\n",
                "JSON {\"uri\":\"http://127.0.0.1:50500/AbCdEf123456/\"}\n",
                "IPv6 ws://[::1]:50500/tok=/ws/\n",
                "Backend API http://127.0.0.1:8000/health ok\n",
            ),
        )
        .unwrap();
        let tail = log_tail(&log);
        assert!(
            !tail.contains("FrffFKRQiFM="),
            "HTTP VM token leaked: {tail}"
        );
        assert!(!tail.contains("lKosYCyuKXo="), "WS VM token leaked: {tail}");
        assert!(
            !tail.contains("AbCdEf123456"),
            "unpadded VM token leaked: {tail}"
        );
        assert!(!tail.contains("tok="), "IPv6 VM token leaked: {tail}");
        assert!(
            tail.contains("http://127.0.0.1:50500/[redacted]/"),
            "missing redacted HTTP URL: {tail}"
        );
        assert!(
            tail.contains("ws://localhost:62291/[redacted]/ws"),
            "missing redacted WS URL: {tail}"
        );
        assert!(
            tail.contains("http://127.0.0.1:8000/health"),
            "normal health endpoint should stay readable: {tail}"
        );
    }

    /// Harm if it fails: a Dart VM Service URI sitting across the 4 KiB `log_tail`
    /// seek boundary loses its scheme prefix and leaks the raw token unredacted.
    #[test]
    fn log_tail_redacts_vm_service_tokens_across_4kib_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("boundary.log");

        // Exact 4 KiB boundary cut (`http://...` -> `ttp://...`) plus sweep
        // across every byte offset of the URI line.
        for pad in [4055usize, 4059, 4060, 4061, 4070, 4085, 4096] {
            let content = format!("http://127.0.0.1:50500/SynthT0kenA=/\n{}", "x".repeat(pad));
            std::fs::write(&log, &content).unwrap();
            let tail = log_tail(&log);
            assert!(
                !tail.contains("SynthT0kenA"),
                "boundary token leaked for pad={pad}: {tail}"
            );
            assert!(
                tail.len() <= LOG_TAIL_BYTES as usize,
                "tail exceeded 4 KiB for pad={pad}: {}",
                tail.len()
            );
        }

        // Larger log (> 4 KiB + lookbehind) with URI right on the 4 KiB boundary.
        let prefixed = format!(
            "{}\nhttp://127.0.0.1:50500/SynthT0kenA=/\n{}",
            "a".repeat(2000),
            "x".repeat(4060)
        );
        std::fs::write(&log, &prefixed).unwrap();
        let tail = log_tail(&log);
        assert!(
            !tail.contains("SynthT0kenA"),
            "prefixed boundary token leaked: {tail}"
        );
        assert!(tail.len() <= LOG_TAIL_BYTES as usize);

        // Single-line log (no newlines at all) with URI crossing the 4 KiB boundary.
        let no_newlines = format!(
            "{} http://127.0.0.1:50500/SynthT0kenB=/ {}",
            "a".repeat(2000),
            "x".repeat(4060)
        );
        std::fs::write(&log, &no_newlines).unwrap();
        let tail = log_tail(&log);
        assert!(
            !tail.contains("SynthT0kenB"),
            "single-line boundary token leaked: {tail}"
        );
        assert!(tail.len() <= LOG_TAIL_BYTES as usize);
    }
}
