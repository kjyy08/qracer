//! macOS: `HOME`, `CFFIXED_USER_HOME`, `TMPDIR` and XDG directories in the
//! sandbox, a keychain file of its own, and Seatbelt (`sandbox-exec`) for
//! `network = "loopback-only"`. Apple marks `sandbox-exec` deprecated; when
//! it is missing, starting fails with `sandbox_unavailable` instead of
//! running without the restriction.

use std::path::{Path, PathBuf};
use std::process::Command;

use qracer_core::profile::{IsolationSpec, KeychainMode, NetworkMode};
use qracer_core::protocol::Warning;
use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};

use super::{Credentials, IsolationDriver, SandboxLayout, xdg_env};

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
const SECURITY: &str = "/usr/bin/security";

pub struct MacosDriver;

impl IsolationDriver for MacosDriver {
    fn home_env(&self, layout: &SandboxLayout) -> Vec<(String, String)> {
        let home = layout.home.display().to_string();
        let mut env = vec![
            ("HOME".to_owned(), home.clone()),
            ("CFFIXED_USER_HOME".to_owned(), home),
            (
                "TMPDIR".to_owned(),
                format!("{}/", layout.tmp_dir.display()),
            ),
        ];
        env.extend(xdg_env(&layout.home));
        env
    }

    fn prepare_credentials(
        &self,
        layout: &SandboxLayout,
        mode: KeychainMode,
    ) -> Result<Credentials> {
        match mode {
            KeychainMode::None | KeychainMode::EnvOverride => {
                Ok((json!({"mode": mode}), Vec::new(), Vec::new()))
            }
            KeychainMode::Ephemeral => {
                let keychain = layout.keychain_dir.join("sandbox.keychain-db");
                let password = password();
                let password_file = layout.policy_dir.join("keychain.password");
                std::fs::write(&password_file, &password).map_err(|e| failed(&e.to_string()))?;
                let _ = crate::private::restrict(&password_file);
                security(
                    layout,
                    &["create-keychain", "-p", &password, &path(&keychain)],
                )?;
                security(
                    layout,
                    &["unlock-keychain", "-p", &password, &path(&keychain)],
                )?;
                Ok((
                    json!({
                        "mode": "ephemeral",
                        "path": keychain,
                        "search_list": "unchanged",
                        "note": "the login keychain and the user's search list are not touched; apps that use the default search list keep reading the login keychain (use env-override for them)",
                    }),
                    vec![
                        ("QRACER_KEYCHAIN".to_owned(), path(&keychain)),
                        (
                            "QRACER_KEYCHAIN_PASSWORD_FILE".to_owned(),
                            path(&password_file),
                        ),
                    ],
                    vec![keychain],
                ))
            }
        }
    }

    fn network(
        &self,
        layout: &SandboxLayout,
        spec: &IsolationSpec,
        writable: &[PathBuf],
        read_only: &[PathBuf],
    ) -> Result<(Vec<String>, Value, Option<Warning>)> {
        let mut denied = vec![layout.policy_dir.clone()];
        denied.extend(read_only.iter().cloned());
        let profile = match spec.network {
            NetworkMode::Allow => {
                return Ok((
                    Vec::new(),
                    json!({"mode": "allow", "enforcement": "none"}),
                    None,
                ));
            }
            NetworkMode::LoopbackOnly => {
                let profile = layout.policy_dir.join("sandbox.sb");
                let mut paths = vec![layout.run_dir.clone()];
                paths.extend(writable.iter().cloned());
                std::fs::write(&profile, seatbelt_profile(&paths, &denied))
                    .map_err(|e| failed(&format!("cannot write {}: {e}", profile.display())))?;
                profile
            }
            NetworkMode::Custom => {
                let profile = PathBuf::from(spec.sandbox_template.as_deref().unwrap_or_default());
                let mut text = std::fs::read_to_string(&profile)
                    .map_err(|e| failed(&format!("cannot read {}: {e}", profile.display())))?;
                text.push('\n');
                text.push_str(&deny_writes(&denied));
                std::fs::write(&profile, text)
                    .map_err(|e| failed(&format!("cannot write {}: {e}", profile.display())))?;
                profile
            }
        };
        if !Path::new(SANDBOX_EXEC).is_file() {
            return Err(Error::new(
                ErrorCode::SandboxFailed,
                format!("{SANDBOX_EXEC} is missing, so the network restriction cannot be enforced"),
            )
            .with_details(json!({"reason": "sandbox_unavailable"})));
        }
        Ok((
            vec![SANDBOX_EXEC.to_owned(), "-f".to_owned(), path(&profile)],
            json!({
                "mode": spec.network,
                "enforcement": "seatbelt",
                "profile": profile,
                "unix_sockets": "inside the sandbox only (no DNS through mDNSResponder)",
                "not_restricted": ["mach and XPC services"],
            }),
            None,
        ))
    }

    fn cleanup(&self, artifacts: &[PathBuf]) -> Vec<String> {
        let mut problems = Vec::new();
        for keychain in artifacts.iter().filter(|p| p.exists()) {
            let status = Command::new(SECURITY)
                .args(["delete-keychain", &path(keychain)])
                .env_clear()
                .status();
            if !status.is_ok_and(|s| s.success()) {
                problems.push(format!("cannot delete keychain {}", keychain.display()));
            }
        }
        problems
    }
}

fn path(path: &Path) -> String {
    path.display().to_string()
}

fn failed(message: &str) -> Error {
    Error::new(ErrorCode::SandboxFailed, message.to_owned())
        .with_details(json!({"reason": "credentials_failed"}))
}

fn password() -> String {
    use std::hash::{BuildHasher, Hasher};
    (0..4)
        .map(|_| {
            format!(
                "{:016x}",
                std::collections::hash_map::RandomState::new()
                    .build_hasher()
                    .finish()
            )
        })
        .collect()
}

/// Runs `security` with the sandbox's home, so any preference it writes
/// lands there and not in the user's.
fn security(layout: &SandboxLayout, args: &[&str]) -> Result<()> {
    let output = Command::new(SECURITY)
        .args(args)
        .env_clear()
        .env("HOME", &layout.home)
        .env("CFFIXED_USER_HOME", &layout.home)
        .output()
        .map_err(|e| failed(&format!("cannot run {SECURITY}: {e}")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(failed(&format!(
            "security {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// Seatbelt rules: outbound network only to localhost and to Unix sockets
/// below `writable` (so not to mDNSResponder: no DNS), writes only below
/// `writable` (and the devices programs write to), never below `denied`.
/// Mach and XPC services stay reachable: Seatbelt with `allow default`
/// does not close them.
pub fn seatbelt_profile(writable: &[PathBuf], denied: &[PathBuf]) -> String {
    let mut paths = Vec::new();
    for path in writable {
        for candidate in [
            path.clone(),
            std::fs::canonicalize(path).unwrap_or_else(|_| path.clone()),
        ] {
            if !paths.contains(&candidate) {
                paths.push(candidate);
            }
        }
    }
    let mut text = String::from(
        "(version 1)\n(allow default)\n(deny network-outbound)\n\
         (allow network-outbound (remote ip \"localhost:*\"))\n",
    );
    for path in &paths {
        text.push_str(&format!(
            "(allow network-outbound (remote unix-socket (subpath {})))\n",
            quote(path)
        ));
    }
    text.push_str("(deny file-write*)\n(allow file-write*\n");
    for path in &paths {
        text.push_str(&format!("  (subpath {})\n", quote(path)));
    }
    text.push_str(
        "  (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/dtracehelper\")\n  \
         (regex #\"^/dev/tty\") (regex #\"^/dev/fd/\"))\n",
    );
    text.push_str(&deny_writes(denied));
    text
}

/// Rules that refuse writes below `paths`; the last matching rule wins, so
/// they go after every allow.
fn deny_writes(paths: &[PathBuf]) -> String {
    let mut text = String::new();
    let mut seen = Vec::new();
    for path in paths {
        for candidate in [
            path.clone(),
            std::fs::canonicalize(path).unwrap_or_else(|_| path.clone()),
        ] {
            if !seen.contains(&candidate) {
                text.push_str(&format!(
                    "(deny file-write* (subpath {}))\n",
                    quote(&candidate)
                ));
                seen.push(candidate);
            }
        }
    }
    text
}

fn quote(path: &Path) -> String {
    let text = path.display().to_string();
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::process::Stdio;

    use super::*;

    #[test]
    fn the_profile_allows_only_loopback_and_the_given_paths() {
        let text = seatbelt_profile(
            &[PathBuf::from("/x/run \"dir\"")],
            &[PathBuf::from("/x/run \"dir\"/policy")],
        );
        assert!(text.contains("(deny network-outbound)"));
        assert!(text.contains("(remote ip \"localhost:*\")"));
        assert!(text.contains("(subpath \"/x/run \\\"dir\\\"\")"), "{text}");
        assert!(
            text.contains("(remote unix-socket (subpath \"/x/run \\\"dir\\\"\"))"),
            "{text}"
        );
        assert!(!text.contains("(remote unix-socket))"), "{text}");
        assert!(
            text.ends_with("(deny file-write* (subpath \"/x/run \\\"dir\\\"/policy\"))\n"),
            "{text}"
        );
    }

    /// Harm if it fails: a sandbox marked loopback-only lets the app reach
    /// outside hosts (or blocks the local API it needs).
    #[test]
    fn loopback_only_programs_reach_localhost_but_not_other_hosts() {
        if !Path::new(SANDBOX_EXEC).is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("sandbox.sb");
        let policy = dir.path().join("policy");
        std::fs::create_dir(&policy).unwrap();
        std::fs::write(
            &profile,
            seatbelt_profile(&[dir.path().to_path_buf()], std::slice::from_ref(&policy)),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let run = |host: &str, port: &str| {
            Command::new(SANDBOX_EXEC)
                .args([
                    "-f",
                    profile.to_str().unwrap(),
                    "/usr/bin/nc",
                    "-v",
                    "-z",
                    "-G",
                    "2",
                    host,
                    port,
                ])
                .stdin(Stdio::null())
                .output()
                .unwrap()
        };
        let local = run("127.0.0.1", &port);
        if String::from_utf8_lossy(&local.stderr).contains("sandbox_apply") {
            return;
        }
        assert!(local.status.success(), "{local:?}");
        let outside = run("192.0.2.1", "80");
        assert!(!outside.status.success(), "{outside:?}");
        let stderr = String::from_utf8_lossy(&outside.stderr);
        assert!(stderr.contains("not permitted"), "{stderr}");
        let outside_dir = tempfile::tempdir().unwrap();
        let probe = outside_dir.path().join("probe");
        let write = Command::new(SANDBOX_EXEC)
            .args(["-f", profile.to_str().unwrap(), "/usr/bin/touch"])
            .arg(&probe)
            .output()
            .unwrap();
        assert!(
            !write.status.success() && !probe.exists(),
            "writes outside the sandbox are refused"
        );
        let touch = |target: &Path| {
            Command::new(SANDBOX_EXEC)
                .args(["-f", profile.to_str().unwrap(), "/usr/bin/touch"])
                .arg(target)
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(
            touch(&dir.path().join("inside")),
            "writes in the sandbox are allowed"
        );
        let mdns = |sandboxed: bool| {
            let mut command = if sandboxed {
                let mut command = Command::new(SANDBOX_EXEC);
                command.args(["-f", profile.to_str().unwrap(), "/usr/bin/nc"]);
                command
            } else {
                Command::new("/usr/bin/nc")
            };
            command
                .args(["-U", "/var/run/mDNSResponder"])
                .stdin(Stdio::null())
                .output()
                .unwrap()
                .status
                .success()
        };
        if mdns(false) {
            assert!(!mdns(true), "DNS through mDNSResponder is closed");
        }
        assert!(
            !touch(&policy.join("sandbox.sb")),
            "the policy directory stays read only"
        );
    }
}
