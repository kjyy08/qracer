use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::time::Duration;

use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::config::VmConfig;

const MAX_FRAME: u64 = 1_048_576;

pub struct Qmp {
    stream: BufReader<UnixStream>,
    id: u64,
    timeout: Duration,
    broken: bool,
}

pub fn failure(reason: &str, message: impl Into<String>) -> Error {
    Error::adapter_failed(message).with_details(json!({"reason": reason}))
}

pub fn timed_out(reason: &str, message: impl Into<String>) -> Error {
    Error::new(ErrorCode::Timeout, message).with_details(json!({"reason": reason}))
}

fn check_socket(path: &Path) -> Result<std::fs::Metadata> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::invalid_args("VM socket has no parent"))?;
    for ancestor in parent.ancestors() {
        let metadata = std::fs::symlink_metadata(ancestor).map_err(|e| {
            failure(
                "vm_socket_untrusted",
                format!("cannot inspect VM socket ancestor: {e}"),
            )
        })?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(failure(
                "vm_socket_untrusted",
                "VM socket ancestors must be real directories without symlinks; use the canonical absolute path",
            ));
        }
    }
    let directory = std::fs::symlink_metadata(parent).map_err(|e| {
        failure(
            "vm_socket_untrusted",
            format!("cannot inspect VM socket directory: {e}"),
        )
    })?;
    let socket = std::fs::symlink_metadata(path).map_err(|e| {
        failure(
            "vm_socket_unavailable",
            format!("cannot inspect VM socket: {e}"),
        )
    })?;
    let uid = unsafe { libc::geteuid() };
    if !directory.is_dir()
        || directory.uid() != uid
        || directory.mode() & 0o077 != 0
        || !socket.file_type().is_socket()
        || socket.uid() != uid
        || socket.mode() & 0o022 != 0
    {
        return Err(failure(
            "vm_socket_untrusted",
            "VM requires a same-owner Unix socket inside a private (0700) directory",
        ));
    }
    Ok(socket)
}

impl Qmp {
    pub fn invalidate(&mut self) {
        self.broken = true;
    }

    pub async fn connect(config: &VmConfig) -> Result<Self> {
        let before = check_socket(&config.socket)?;
        let stream = tokio::time::timeout(config.timeout(), UnixStream::connect(&config.socket))
            .await
            .map_err(|_| timed_out("vm_connect_timeout", "VM connection timed out"))?
            .map_err(|e| {
                failure(
                    "vm_socket_unavailable",
                    format!("cannot connect VM socket: {e}"),
                )
            })?;
        let after = check_socket(&config.socket)?;
        let peer = stream.peer_cred().map_err(|e| {
            failure(
                "vm_socket_untrusted",
                format!("cannot identify VM socket peer: {e}"),
            )
        })?;
        if before.dev() != after.dev() || before.ino() != after.ino() || peer.uid() != before.uid()
        {
            return Err(failure(
                "vm_socket_changed",
                "VM socket identity changed during connection",
            ));
        }
        let mut qmp = Self {
            stream: BufReader::new(stream),
            id: 0,
            timeout: config.timeout(),
            broken: false,
        };
        let greeting = tokio::time::timeout(config.timeout(), qmp.read())
            .await
            .map_err(|_| timed_out("vm_greeting_timeout", "VM QMP greeting timed out"))??;
        if !greeting["QMP"].is_object() {
            return Err(failure(
                "vm_protocol",
                "the socket did not send a QMP greeting",
            ));
        }
        qmp.call("qmp_capabilities", json!({})).await?;
        qmp.check(config).await?;
        Ok(qmp)
    }

    async fn read(&mut self) -> Result<Value> {
        let mut line = Vec::new();
        (&mut self.stream)
            .take(MAX_FRAME + 1)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|e| failure("vm_disconnected", format!("VM QMP read failed: {e}")))?;
        if line.is_empty() {
            return Err(failure("vm_disconnected", "VM closed the QMP connection"));
        }
        if line.len() as u64 > MAX_FRAME || line.last() != Some(&b'\n') {
            return Err(failure(
                "vm_protocol",
                "VM QMP response exceeded the frame limit or was truncated",
            ));
        }
        serde_json::from_slice(&line)
            .map_err(|e| failure("vm_protocol", format!("invalid QMP response: {e}")))
    }

    async fn exchange(&mut self, command: &str, args: Value) -> Result<Value> {
        self.id += 1;
        let mut bytes =
            serde_json::to_vec(&json!({"execute": command, "arguments": args, "id": self.id}))
                .unwrap();
        bytes.push(b'\n');
        self.stream
            .get_mut()
            .write_all(&bytes)
            .await
            .map_err(|e| failure("vm_disconnected", format!("VM QMP write failed: {e}")))?;
        for _ in 0..128 {
            let reply = self.read().await?;
            if reply.get("event").is_some() {
                continue;
            }
            if reply["id"].as_u64() != Some(self.id) {
                return Err(failure(
                    "vm_protocol",
                    "VM returned a mismatched command id",
                ));
            }
            if let Some(error) = reply.get("error") {
                return Err(failure(
                    "vm_command_rejected",
                    format!("QMP {command} failed: {error}"),
                ));
            }
            return reply.get("return").cloned().ok_or_else(|| {
                failure(
                    "vm_protocol",
                    "VM QMP response has neither return nor error",
                )
            });
        }
        Err(failure(
            "vm_protocol",
            "VM sent too many events without a command response",
        ))
    }

    pub async fn call(&mut self, command: &str, args: Value) -> Result<Value> {
        if self.broken {
            return Err(failure(
                "vm_connection_unusable",
                "VM connection failed; cleanup and explicitly prepare a new session",
            ));
        }
        let result = match tokio::time::timeout(self.timeout, self.exchange(command, args)).await {
            Ok(result) => result,
            Err(_) => Err(timed_out("vm_command_timeout", "VM QMP command timed out")),
        };
        if let Err(error) = &result {
            self.broken = error.details["reason"] != "vm_command_rejected";
        }
        result
    }

    pub async fn check(&mut self, config: &VmConfig) -> Result<()> {
        let identity = self.call("query-uuid", json!({})).await?;
        if identity["UUID"].as_str() != Some(config.uuid.as_str()) {
            self.broken = true;
            return Err(failure(
                "vm_identity_mismatch",
                "QMP guest UUID differs from the explicitly configured target",
            ));
        }
        let status = self.call("query-status", json!({})).await?;
        if status["running"] != true || status["status"] != "running" {
            return Err(failure(
                "vm_not_running",
                "VM must already be running; qracer will not start or resume it",
            ));
        }
        let mice = self.call("query-mice", json!({})).await?;
        if !mice.as_array().is_some_and(|mice| {
            mice.iter()
                .any(|m| m["current"] == true && m["absolute"] == true)
        }) {
            return Err(failure(
                "vm_absolute_pointer_required",
                "VM must already have an active absolute pointing device",
            ));
        }
        Ok(())
    }

    pub async fn release(&mut self, events: Vec<Value>) -> bool {
        if events.is_empty() {
            return true;
        }
        if !self.broken {
            return self
                .call("input-send-event", json!({"events":events}))
                .await
                .is_ok();
        }
        self.id += 1;
        let mut bytes = serde_json::to_vec(
            &json!({"execute":"input-send-event", "arguments":{"events":events},"id":self.id}),
        )
        .unwrap();
        bytes.push(b'\n');
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            self.stream.get_mut().write_all(&bytes),
        )
        .await;
        false
    }

    pub async fn capture(&mut self) -> Result<(Vec<u8>, u32, u32)> {
        let dir = tempfile::Builder::new()
            .prefix("qracer-vm-")
            .tempdir()
            .map_err(|e| {
                failure(
                    "vm_capture",
                    format!("cannot create temporary guest capture: {e}"),
                )
            })?;
        let path = dir.path().join("guest.png");
        self.call("screendump", json!({"filename":path, "format":"png"}))
            .await?;
        let metadata = std::fs::symlink_metadata(&path).map_err(|e| {
            failure(
                "vm_capture",
                format!("QEMU did not write guest pixels: {e}"),
            )
        })?;
        if !metadata.is_file() || metadata.len() > 32 * 1024 * 1024 {
            return Err(failure(
                "vm_capture",
                "guest screenshot is not a regular PNG within 32 MiB",
            ));
        }
        let bytes = std::fs::read(&path)
            .map_err(|e| failure("vm_capture", format!("cannot read guest pixels: {e}")))?;
        let (w, h) = qracer_core::evidence::png_size(&bytes)
            .filter(|(w, h)| (2..=16384).contains(w) && (2..=16384).contains(h))
            .ok_or_else(|| failure("vm_capture", "guest screenshot has invalid PNG dimensions"))?;
        Ok((bytes, w, h))
    }
}
