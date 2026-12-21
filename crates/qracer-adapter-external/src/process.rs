//! Running the adapter executable once: JSON on stdin, bounded stdout and
//! stderr, a timeout, and cleanup of the whole process tree.
//!
//! Unix: the child starts a new process group; when it finishes or times out
//! the group gets SIGTERM, then SIGKILL after a grace period, so grandchildren
//! do not outlive the call. Windows: the child starts suspended, is put in a
//! job object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` (a failed assignment
//! kills it and fails the call) and only then resumed, so no grandchild can
//! start outside the job; the job is terminated and closed at the end.
//!
//! The environment is cleared; only the configured variables are passed, and
//! on Windows also the few a program needs to start at all (see
//! [`qracer_process::WINDOWS_BASE_ENV`]).

use std::process::Stdio;
use std::time::{Duration, Instant};

use qracer_core::{Error, ErrorCode, Result};
use qracer_process::{ProcessTree, base_env};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::config::ExternalAdapterConfig;

/// How long to keep draining stderr after the process tree is gone.
const STDERR_LINGER: Duration = Duration::from_millis(500);

/// What one run produced.
#[derive(Debug)]
pub struct RunOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stderr_truncated: bool,
    pub exit_code: Option<i32>,
    pub duration: Duration,
}

/// Outcome of a run that did not produce usable stdout.
#[derive(Debug)]
pub struct RunFailure {
    pub error: Error,
    pub stderr: Vec<u8>,
    pub stderr_truncated: bool,
    pub duration: Duration,
}

/// Runs the program once with `input` on stdin.
pub async fn run(config: &ExternalAdapterConfig, input: &[u8]) -> Result<RunOutput, RunFailure> {
    let started = Instant::now();
    let mut command = Command::new(&config.program);
    command
        .args(&config.args)
        .env_clear()
        .envs(base_env(cfg!(windows), |name| std::env::var_os(name)))
        .envs(&config.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    ProcessTree::configure(&mut command);

    let start_failure = |message: String| RunFailure {
        error: Error::adapter_failed(message),
        stderr: Vec::new(),
        stderr_truncated: false,
        duration: started.elapsed(),
    };
    let mut child = command
        .spawn()
        .map_err(|e| start_failure(format!("cannot start {}: {e}", config.program.display())))?;
    // If this future is dropped (the request was cancelled), the guards kill
    // the process group and stop the stderr reader.
    let mut tree = ProcessTree::adopt(&mut child).map_err(|e| {
        start_failure(format!(
            "cannot contain {} in a process group or job: {e}",
            config.program.display()
        ))
    })?;

    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let mut stderr_task = AbortOnDrop(Some(tokio::spawn(read_truncated(
        stderr,
        config.max_stderr_bytes,
    ))));

    let input = input.to_vec();
    let max_stdout = config.max_stdout_bytes;
    let exchange = async {
        let write = async move {
            if let Some(mut stdin) = stdin {
                // A program that ignores stdin may close it early; that is not an error.
                let _ = stdin.write_all(&input).await;
                let _ = stdin.shutdown().await;
            }
        };
        let read = read_limited(stdout, max_stdout);
        tokio::pin!(write, read);
        // Once stdout is done (end of stream or over the limit), stop writing:
        // a program that never reads stdin would otherwise block the write
        // forever and turn an output limit into a timeout. Dropping the write
        // future closes stdin.
        let mut written = false;
        loop {
            tokio::select! {
                read = &mut read => return read,
                _ = &mut write, if !written => written = true,
            }
        }
    };

    let outcome = match tokio::time::timeout(config.timeout(), exchange).await {
        Err(_) => Err(Error::new(
            ErrorCode::Timeout,
            format!("adapter did not finish within {} ms", config.timeout_ms),
        )),
        Ok(Err(LimitExceeded)) => Err(Error::new(
            ErrorCode::OutputLimit,
            format!("adapter wrote more than {max_stdout} bytes to stdout"),
        )),
        Ok(Ok(stdout)) => {
            let remaining = config.timeout().saturating_sub(started.elapsed());
            match tokio::time::timeout(remaining, child.wait()).await {
                Ok(Ok(status)) => Ok((stdout, status.code())),
                Ok(Err(e)) => Err(Error::adapter_failed(format!("wait failed: {e}"))),
                Err(_) => Err(Error::new(
                    ErrorCode::Timeout,
                    format!("adapter did not exit within {} ms", config.timeout_ms),
                )),
            }
        }
    };

    tree.terminate(&mut child).await;
    let (stderr, stderr_truncated) = match stderr_task.0.take() {
        Some(task) => match tokio::time::timeout(STDERR_LINGER, task).await {
            Ok(Ok(read)) => read,
            _ => (Vec::new(), false),
        },
        None => (Vec::new(), false),
    };
    let duration = started.elapsed();
    match outcome {
        Ok((stdout, exit_code)) => Ok(RunOutput {
            stdout,
            stderr,
            stderr_truncated,
            exit_code,
            duration,
        }),
        Err(error) => Err(RunFailure {
            error,
            stderr,
            stderr_truncated,
            duration,
        }),
    }
}

#[derive(Debug)]
struct LimitExceeded;

/// Aborts the task when dropped, unless it was taken out.
struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

/// Reads to end of stream, failing as soon as more than `max` bytes arrive.
async fn read_limited<R: AsyncRead + Unpin>(
    mut reader: R,
    max: usize,
) -> Result<Vec<u8>, LimitExceeded> {
    let mut data = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let read = match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => return Ok(data),
            Ok(read) => read,
        };
        if data.len() + read > max {
            return Err(LimitExceeded);
        }
        data.extend_from_slice(&buffer[..read]);
    }
}

/// Reads to end of stream, keeping the first `max` bytes and discarding the rest.
async fn read_truncated<R: AsyncRead + Unpin>(mut reader: R, max: usize) -> (Vec<u8>, bool) {
    let mut data = Vec::new();
    let mut truncated = false;
    let mut buffer = [0u8; 8192];
    loop {
        let read = match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => return (data, truncated),
            Ok(read) => read,
        };
        let room = max.saturating_sub(data.len());
        if read > room {
            truncated = true;
        }
        data.extend_from_slice(&buffer[..read.min(room)]);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn config(program: &str, args: &[&str], timeout_ms: u64) -> ExternalAdapterConfig {
        ExternalAdapterConfig {
            program: PathBuf::from(program),
            args: args.iter().map(|a| a.to_string()).collect(),
            timeout_ms,
            max_stdout_bytes: 1024 * 1024,
            max_stderr_bytes: 1024,
            env: Default::default(),
        }
    }

    fn alive(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only checks for existence.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[tokio::test]
    async fn output_limit_is_reported_when_the_program_never_reads_stdin() {
        // The program writes past the stdout limit, then keeps running
        // without ever reading stdin (and without dying of SIGPIPE). The
        // input is far larger than a pipe buffer, so the write never finishes.
        let config = config(
            "/bin/sh",
            &[
                "-c",
                "/bin/dd if=/dev/zero bs=1048576 count=2 2>/dev/null; /bin/sleep 30",
            ],
            10_000,
        );
        let input = vec![b' '; 4 * 1024 * 1024];
        let started = Instant::now();
        let failure = run(&config, &input).await.unwrap_err();
        assert_eq!(
            failure.error.code,
            ErrorCode::OutputLimit,
            "{:?}",
            failure.error
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn cancelled_call_kills_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let script = format!(
            "/bin/sleep 60 & echo $! > {}; /bin/sleep 60",
            pid_file.display()
        );
        let config = config("/bin/sh", &["-c", &script], 60_000);
        let call = tokio::spawn(async move { run(&config, b"{}").await });

        let deadline = Instant::now() + Duration::from_secs(10);
        let grandchild: libc::pid_t = loop {
            if let Some(pid) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|t| t.trim().parse().ok())
            {
                break pid;
            }
            assert!(Instant::now() < deadline, "the script did not start");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(alive(grandchild));

        // The daemon aborts request tasks on shutdown; that drops the future.
        call.abort();
        let _ = call.await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(grandchild) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !alive(grandchild),
            "grandchild {grandchild} outlived the cancelled call"
        );
    }
}
