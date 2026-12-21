//! Shared helpers for browser tests (included with `#[path]` by the web
//! adapter's and the CLI's test crates).
//!
//! Browser tests start a real Chrome, so they are heavy and need a browser.
//! They run only with `QRACER_BROWSER_TESTS=1`; otherwise each test writes a
//! line saying it was skipped (straight to stderr, so `cargo test` shows it
//! even for passing tests) and returns. With the variable set, a missing
//! browser fails the test. `QRACER_TEST_BROWSER=/path/to/chrome` picks the
//! executable; otherwise the adapter searches the standard locations.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub const ENABLE_ENV: &str = "QRACER_BROWSER_TESTS";
pub const BROWSER_ENV: &str = "QRACER_TEST_BROWSER";

/// Whether browser tests are on; prints a skip notice for `test` when not.
pub fn enabled(test: &str) -> bool {
    if std::env::var(ENABLE_ENV).as_deref() == Ok("1") {
        return true;
    }
    let _ = writeln!(
        std::io::stderr(),
        "SKIPPED {test}: browser tests are off; set {ENABLE_ENV}=1 to run them (needs Chrome or Chromium)"
    );
    false
}

/// `QRACER_TEST_BROWSER`, if set.
pub fn browser_override() -> Option<PathBuf> {
    std::env::var_os(BROWSER_ENV).map(PathBuf::from)
}

/// Browser tests run one at a time, also across tests of one binary.
pub static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/web")
}

/// Serves `tests/fixtures/web` on a local port for the life of the test
/// process; returns the base URL with a trailing slash.
pub fn serve_fixtures() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || answer(stream));
        }
    });
    format!("http://127.0.0.1:{port}/")
}

fn answer(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut request = Vec::new();
    let mut buffer = [0u8; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(n) => request.extend_from_slice(&buffer[..n]),
        }
    }
    let text = String::from_utf8_lossy(&request);
    let path = text
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .trim_start_matches('/');
    let name = if path.is_empty() { "index.html" } else { path };
    let file = fixtures().join(name);
    let (status, body) = match (name.contains(".."), std::fs::read(&file)) {
        (false, Ok(body)) => ("200 OK", body),
        _ => ("404 Not Found", b"not found".to_vec()),
    };
    let content_type = if name.ends_with(".html") {
        "text/html; charset=utf-8"
    } else {
        "text/plain"
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(&body);
}

/// `pgrep -fl <pattern>` output (empty when nothing matches).
pub fn processes_matching(pattern: &str) -> String {
    let output = Command::new("pgrep")
        .args(["-fl", pattern])
        .output()
        .expect("pgrep runs");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Waits until no process command line contains `pattern`.
pub fn wait_no_processes(pattern: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let found = processes_matching(pattern);
        if found.is_empty() || Instant::now() >= deadline {
            return found;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Body of `GET <path>` on 127.0.0.1:<port>. Reads `Content-Length` bytes
/// (Chrome's DevTools server does not close the connection), with a timeout.
pub fn http_get(port: u16, path: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let _ = write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    let mut data = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok());
            if let Some(length) = length
                && data.len() >= end + 4 + length
            {
                return String::from_utf8_lossy(&data[end + 4..end + 4 + length]).into_owned();
            }
        }
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => data.extend_from_slice(&buffer[..n]),
        }
    }
    let text = String::from_utf8_lossy(&data).into_owned();
    text.split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or_default()
}
