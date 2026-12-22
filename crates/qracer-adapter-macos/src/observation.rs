//! Capability-driven, application-owned pixels. No Window Server capture,
//! activation, event delivery or process launch belongs in this module.
use async_tungstenite::{
    WebSocketStream,
    tokio::{ConnectStream, connect_async},
    tungstenite::Message,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::StreamExt;
use qracer_core::adapter::CaptureInfo;
use qracer_core::{Error, ErrorCode, Result};
use reqwest::Url;
use serde_json::{Value, json};
use std::time::Duration;

const MAX_IMAGE: usize = 64 * 1024 * 1024;
static OBJECT_GROUP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
pub const OS_NOTICE: &str =
    "macOS displays a screen-recording indicator in the menu bar when this system capture is used";

pub struct Image {
    pub png: Vec<u8>,
    pub info: CaptureInfo,
    pub viewport: bool,
}

pub fn info(source: &str, system: bool) -> CaptureInfo {
    CaptureInfo {
        target_id: None,
        process_id: None,
        source: source.into(),
        system_recording_indicator: system,
        coordinate_space: if system { "window" } else { "renderer" }.into(),
        notice: system.then(|| OS_NOTICE.into()),
    }
}

fn failed(reason: &str, message: &str) -> Error {
    Error::adapter_failed(message)
        .with_details(json!({"reason": reason, "system_capture_attempted": false}))
}

pub fn endpoint(text: &str) -> Result<Url> {
    let mut url = Url::parse(text).map_err(|_| {
        Error::invalid_args("capture_endpoint must be a loopback HTTP or WebSocket URL")
    })?;
    let host = url.host_str().unwrap_or("").trim_matches(['[', ']']);
    let local = host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !local
        || !matches!(url.scheme(), "http" | "ws")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::invalid_args(
            "capture_endpoint must use loopback http/ws without user info or a fragment",
        ));
    }
    if host == "localhost" {
        url.set_host(Some("127.0.0.1"))
            .map_err(|_| Error::invalid_args("invalid loopback endpoint"))?;
    }
    Ok(url)
}

pub struct Rpc {
    socket: WebSocketStream<ConnectStream>,
    next: u64,
    vm: bool,
}
impl Rpc {
    async fn open(url: &Url, vm: bool) -> Result<Self> {
        let (socket, _) = connect_async(url.as_str()).await.map_err(|_| {
            failed(
                "internal_endpoint_unavailable",
                "cannot connect to the target's internal capture endpoint",
            )
        })?;
        Ok(Self {
            socket,
            next: 0,
            vm,
        })
    }
    pub async fn call(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        let mut request = json!({"id": id, "method": method, "params": params});
        if self.vm {
            request["jsonrpc"] = json!("2.0");
        }
        if let Some(session) = session {
            request["sessionId"] = json!(session);
        }
        self.socket
            .send(Message::Text(request.to_string().into()))
            .await
            .map_err(|_| {
                failed(
                    "internal_capture_failed",
                    "internal capture request could not be sent",
                )
            })?;
        loop {
            let response = self.message(method).await?;
            if response["id"].as_u64() != Some(id) {
                continue;
            }
            if let Some(error) = response.get("error") {
                return Err(failed(
                    "internal_capture_failed",
                    "target rejected an internal capture request",
                )
                .with_details(json!({"reason":"internal_capture_failed", "method":method,
                            "rpc_code":error["code"], "system_capture_attempted":false})));
            }
            return response.get("result").cloned().ok_or_else(|| {
                failed(
                    "internal_protocol_invalid",
                    "internal capture result is absent",
                )
            });
        }
    }

    /// The next reply or event, whichever comes first.
    pub async fn next_message(&mut self) -> Result<Value> {
        self.message("streamNotify").await
    }

    async fn message(&mut self, method: &str) -> Result<Value> {
        while let Some(message) = self.socket.next().await {
            let message = message.map_err(|_| {
                failed(
                    "internal_capture_failed",
                    "internal capture connection failed",
                )
            })?;
            if let Message::Text(text) = message {
                if text.len() > MAX_IMAGE * 2 {
                    return Err(failed(
                        "internal_capture_too_large",
                        "internal capture response exceeds the size limit",
                    ));
                }
                return serde_json::from_str(&text).map_err(|parse_error| {
                    failed(
                        "internal_protocol_invalid",
                        "internal capture returned invalid JSON",
                    ).with_details(json!({"reason":"internal_protocol_invalid","method":method,"parse_error":parse_error.to_string(),"system_capture_attempted":false}))
                });
            }
        }
        Err(failed(
            "internal_capture_failed",
            "target closed the internal capture connection",
        ))
    }
}

/// Connects to the Dart VM service at `base` and checks that it runs in `pid`.
pub async fn connect_vm(pid: i32, base: Url) -> Result<Rpc> {
    let mut ws = base;
    ws.set_scheme("ws")
        .map_err(|_| Error::invalid_args("invalid VM endpoint scheme"))?;
    let trimmed = ws.path().trim_end_matches('/').to_owned();
    if trimmed.ends_with("/ws") {
        if trimmed.len() != ws.path().len() {
            ws.set_path(&trimmed);
        }
    } else {
        ws.set_path(&format!("{trimmed}/ws"));
    }
    let mut rpc = Rpc::open(&ws, true).await?;
    let vm = rpc.call("getVM", json!({}), None).await?;
    if vm["type"] != "VM" || vm["pid"].as_i64() != Some(i64::from(pid)) {
        return Err(failed(
            "internal_identity_mismatch",
            "VM service does not belong to the target process",
        ));
    }
    Ok(rpc)
}

fn image(value: &Value, field: &str, source: &str) -> Result<Image> {
    let data = value[field].as_str().ok_or_else(|| {
        failed(
            "internal_capture_invalid",
            "internal capture did not return PNG data",
        )
    })?;
    if data.len() > MAX_IMAGE * 2 {
        return Err(failed(
            "internal_capture_too_large",
            "internal image exceeds the size limit",
        ));
    }
    let png = STANDARD.decode(data).map_err(|_| {
        failed(
            "internal_capture_invalid",
            "internal image is not valid base64",
        )
    })?;
    let bounded = qracer_core::evidence::png_size(&png).is_some_and(|(w, h)| {
        w <= 16384 && h <= 16384 && u64::from(w) * u64::from(h) <= 128 * 1024 * 1024
    });
    if png.len() > MAX_IMAGE || !bounded {
        return Err(failed(
            "internal_capture_invalid",
            "internal image is not a nonempty bounded PNG",
        ));
    }
    Ok(Image {
        png,
        info: info(source, false),
        viewport: false,
    })
}

async fn http_json(client: &reqwest::Client, url: Url) -> Result<Option<Value>> {
    let mut response = client.get(url).send().await.map_err(|_| {
        failed(
            "internal_endpoint_unavailable",
            "internal endpoint could not be queried",
        )
    })?;
    if !response.status().is_success() {
        return Ok(None);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| {
        failed(
            "internal_protocol_invalid",
            "cannot read internal endpoint metadata",
        )
    })? {
        if body.len() + chunk.len() > 1024 * 1024 {
            return Err(failed(
                "internal_protocol_invalid",
                "internal endpoint metadata is too large",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&body).ok())
}

async fn capture_inner(
    pid: i32,
    base: Url,
    target: Option<&str>,
    limit: Duration,
) -> Result<Option<Image>> {
    if base.scheme() == "http" {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(limit)
            .build()
            .map_err(|_| {
                failed(
                    "internal_capture_failed",
                    "cannot create internal capture client",
                )
            })?;
        let mut discovery = base.clone();
        discovery.set_path(&format!(
            "{}/json/version",
            base.path().trim_end_matches('/')
        ));
        if let Some(version) = http_json(&client, discovery).await?
            && let Some(address) = version["webSocketDebuggerUrl"].as_str()
        {
            let ws = endpoint(address)?;
            if ws.port_or_known_default() != base.port_or_known_default() {
                return Err(failed(
                    "internal_identity_mismatch",
                    "debug endpoint changed its port",
                ));
            }
            let mut rpc = Rpc::open(&ws, false).await?;
            let processes = rpc
                .call("SystemInfo.getProcessInfo", json!({}), None)
                .await?;
            if !processes["processInfo"].as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|p| p["type"] == "browser" && p["id"].as_i64() == Some(i64::from(pid)))
            }) {
                return Err(failed(
                    "internal_identity_mismatch",
                    "CDP browser does not belong to the target process",
                ));
            }
            let targets = rpc.call("Target.getTargets", json!({}), None).await?;
            let pages: Vec<_> = targets["targetInfos"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| p["type"] == "page" && target.is_none_or(|id| p["targetId"] == id))
                .collect();
            if pages.is_empty() && target.is_some() {
                return Err(failed(
                    "internal_capture_target_missing",
                    "the requested renderer target is not available",
                ));
            }
            if pages.is_empty() {
                return Ok(None);
            }
            if pages.len() != 1 {
                return Err(failed(
                    "internal_capture_ambiguous",
                    "multiple renderer targets exist; provide capture_target",
                ));
            }
            let attached = rpc
                .call(
                    "Target.attachToTarget",
                    json!({"targetId": pages[0]["targetId"], "flatten": true}),
                    None,
                )
                .await?;
            let session = attached["sessionId"].as_str().ok_or_else(|| {
                failed(
                    "internal_protocol_invalid",
                    "CDP did not return a target session",
                )
            })?;
            let screenshot = rpc
                .call(
                    "Page.captureScreenshot",
                    json!({"format":"png", "fromSurface":true, "captureBeyondViewport":false}),
                    Some(session),
                )
                .await?;
            let mut result = image(&screenshot, "data", "cdp")?;
            result.info.target_id = pages[0]["targetId"].as_str().map(str::to_owned);
            result.info.process_id = Some(pid);
            let _ = rpc.socket.close(None).await;
            return Ok(Some(result));
        }
    }
    let mut rpc = connect_vm(pid, base).await?;
    let views = match rpc.call("_flutter.listViews", json!({}), None).await {
        Err(error) if error.details["rpc_code"] == -32601 => return Ok(None),
        other => other?,
    };
    let views = views["views"].as_array().ok_or_else(|| {
        failed(
            "internal_protocol_invalid",
            "VM service did not list render views",
        )
    })?;
    if views.is_empty() && target.is_some() {
        return Err(failed(
            "internal_capture_target_missing",
            "the requested render view is not available",
        ));
    }
    if views.is_empty() {
        return Ok(None);
    }
    // The engine screenshot extension may choose any view. Do not guess a
    // native-window mapping or capture another view when more than one exists.
    if views.len() != 1 || target.is_some_and(|id| views[0]["id"] != id) {
        return Err(failed(
            "internal_capture_ambiguous",
            "VM screenshot requires exactly one matching render view",
        ));
    }
    let inspector = if let Some(isolate) = views[0]["isolate"]["id"].as_str() {
        let state = rpc
            .call("getIsolate", json!({"isolateId":isolate}), None)
            .await?;
        let supports = |method: &str| {
            state["extensionRPCs"]
                .as_array()
                .is_some_and(|methods| methods.iter().any(|m| m == method))
        };
        if [
            "ext.flutter.inspector.getRootWidget",
            "ext.flutter.inspector.screenshot",
            "ext.flutter.inspector.disposeGroup",
        ]
        .iter()
        .all(|m| supports(m))
        {
            Some((
                isolate.to_owned(),
                supports("ext.flutter.inspector.getChildren"),
            ))
        } else {
            None
        }
    } else {
        None
    };
    let surface = rpc.call("_flutter.screenshot", json!({}), None).await;
    let mut result = if let Ok(screenshot) = &surface {
        let mut image = image(screenshot, "screenshot", "vm_service")?;
        image.viewport = true;
        image
    } else if let Some((isolate, children_supported)) = inspector {
        if !surface
            .as_ref()
            .err()
            .is_some_and(|e| matches!(e.details["rpc_code"].as_i64(), Some(-32000 | -32601)))
        {
            return Err(surface.err().unwrap());
        }
        let group = format!(
            "qracer_capture_{}_{}",
            std::process::id(),
            OBJECT_GROUP.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let captured = async {
            let root = rpc.call("ext.flutter.inspector.getRootWidget",
                json!({"isolateId":isolate,"objectGroup":group}),None).await?;
            let mut nodes = std::collections::VecDeque::from([root["result"].clone()]);
            let mut seen = std::collections::HashSet::new();
            for index in 0..64 {
                let Some(node) = nodes.pop_front() else { break; };
                if let Some(id) = node["valueId"].as_str() {
                    let screenshot = rpc.call("ext.flutter.inspector.screenshot",json!({"isolateId":isolate,"id":id,"width":"4096","height":"4096","maxPixelRatio":"1"}),None).await?;
                    if screenshot["result"].is_string() {
                        let mut captured = image(&screenshot,"result","vm_service_inspector")?;
                        captured.viewport = index == 0;
                        return Ok(captured);
                    }
                }
                if children_supported && let Some(id) = node["objectId"].as_str() && seen.insert(id.to_owned()) {
                    let children = rpc.call("ext.flutter.inspector.getChildren",
                        json!({"isolateId":isolate,"arg":id,"objectGroup":group}),None).await?;
                    if let Some(children) = children["result"].as_array() {
                        nodes.extend(children.iter().take(64usize.saturating_sub(nodes.len())).cloned());
                    }
                }
            }
            Err(failed("internal_capture_not_ready", "the renderer has no paintable view yet"))
        }.await;
        let _ = rpc
            .call(
                "ext.flutter.inspector.disposeGroup",
                json!({"isolateId":isolate,"objectGroup":group}),
                None,
            )
            .await;
        let mut image = captured?;
        image.info.notice = Some(
            "the engine surface was unavailable; used the advertised in-app inspector renderer"
                .into(),
        );
        image
    } else {
        return Err(surface.err().unwrap());
    };
    result.info.target_id = views[0]["id"].as_str().map(str::to_owned);
    result.info.process_id = Some(pid);
    let _ = rpc.socket.close(None).await;
    Ok(Some(result))
}

pub async fn capture(
    pid: i32,
    address: Option<&str>,
    target: Option<&str>,
    limit: Duration,
) -> Result<Option<Image>> {
    let Some(address) = address else {
        return Ok(None);
    };
    let base = endpoint(address)?;
    tokio::time::timeout(limit, capture_inner(pid, base, target, limit))
        .await
        .map_err(|_| {
            failed(
                "internal_capture_timeout",
                "internal capture timed out; no system capture was attempted",
            )
        })?
}

pub fn require_system_permission(allowed: bool) -> Result<CaptureInfo> {
    if !allowed {
        return Err(Error::new(ErrorCode::Unsupported, "no app-internal pixels are available; accessibility observation remains available")
            .with_details(json!({"reason":"pixels_unavailable", "system_capture_attempted":false,
                "hint":"provide capture_endpoint, or explicitly allow system capture with --allow-system-capture",
                "system_capture_notice":OS_NOTICE})));
    }
    Ok(info("operating_system", true))
}

/// Opens `path` without following symlinks in any ancestor directory or the
/// final component, returning the single open file descriptor (`None` if the
/// file or any ancestor directory does not exist yet).
fn open_endpoint_file_nofollow(path: &std::path::Path) -> Result<Option<std::fs::File>> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    if !path.is_absolute() {
        return Err(Error::invalid_args(format!(
            "capture_endpoint_file {} must be an absolute path",
            path.display()
        )));
    }
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(part) => parts.push(part),
            Component::ParentDir | Component::Prefix(_) => {
                return Err(Error::invalid_args(format!(
                    "capture_endpoint_file {} must not contain parent traversal",
                    path.display()
                )));
            }
        }
    }
    let Some((leaf, parents)) = parts.split_last() else {
        return Err(Error::invalid_args(format!(
            "capture_endpoint_file {} must be a regular file",
            path.display()
        )));
    };

    // SAFETY: "/" is a valid NUL-terminated path; the returned descriptor is
    // immediately wrapped in OwnedFd on success.
    let root_fd = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        let error = std::io::Error::last_os_error();
        return Err(Error::invalid_args(format!(
            "capture_endpoint_file {} cannot open root directory: {error}",
            path.display()
        )));
    }
    // SAFETY: `root_fd >= 0` is a freshly opened owned descriptor.
    let mut dir_fd = unsafe { OwnedFd::from_raw_fd(root_fd) };

    for part in parents {
        let name = CString::new(part.as_bytes()).map_err(|_| {
            Error::invalid_args(format!(
                "capture_endpoint_file {} contains an invalid path component",
                path.display()
            ))
        })?;
        // SAFETY: `dir_fd` is an open directory fd and `name` is NUL-terminated.
        let next_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            let error = std::io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                Some(libc::ELOOP | libc::ENOTDIR) => Err(Error::invalid_args(format!(
                    "capture_endpoint_file {} ancestors must be real directories without symlinks; use the canonical absolute path",
                    path.display()
                ))),
                _ => Err(Error::invalid_args(format!(
                    "capture_endpoint_file {} cannot be read: {error}",
                    path.display()
                ))),
            };
        }
        // SAFETY: `next_fd >= 0` is a freshly opened owned descriptor.
        dir_fd = unsafe { OwnedFd::from_raw_fd(next_fd) };
    }

    let leaf_name = CString::new(leaf.as_bytes()).map_err(|_| {
        Error::invalid_args(format!(
            "capture_endpoint_file {} contains an invalid file name",
            path.display()
        ))
    })?;
    // SAFETY: `dir_fd` is an open directory fd and `leaf_name` is NUL-terminated.
    let file_fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            leaf_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if file_fd < 0 {
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOENT) => Ok(None),
            Some(libc::ELOOP) => Err(Error::invalid_args(format!(
                "capture_endpoint_file {} must be a regular file, not a symlink",
                path.display()
            ))),
            _ => Err(Error::invalid_args(format!(
                "capture_endpoint_file {} cannot be read: {error}",
                path.display()
            ))),
        };
    }
    // SAFETY: `file_fd >= 0` is a freshly opened owned descriptor.
    Ok(Some(std::fs::File::from(unsafe {
        OwnedFd::from_raw_fd(file_fd)
    })))
}

/// Reads a loopback capture endpoint from a regular file (<= 8 KiB) containing
/// either Dart service-info JSON (`{"uri": "..."}`) or a single loopback URL line.
/// Missing or empty files return `Ok(None)`; symlinks (leaf or ancestor),
/// oversized files, non-regular files, or non-loopback URLs return an error
/// instead of silently falling back.
pub fn read_endpoint_file(path: &std::path::Path) -> Result<Option<String>> {
    use std::io::Read;

    let Some(file) = open_endpoint_file_nofollow(path)? else {
        return Ok(None);
    };
    let meta = file.metadata().map_err(|error| {
        Error::invalid_args(format!(
            "capture_endpoint_file {} cannot be inspected: {error}",
            path.display()
        ))
    })?;
    if !meta.file_type().is_file() {
        return Err(Error::invalid_args(format!(
            "capture_endpoint_file {} must be a regular file",
            path.display()
        )));
    }
    if meta.len() > 8192 {
        return Err(Error::invalid_args(format!(
            "capture_endpoint_file {} exceeds 8192 bytes",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(8193).read_to_end(&mut bytes).map_err(|error| {
        Error::invalid_args(format!(
            "capture_endpoint_file {} cannot be read: {error}",
            path.display()
        ))
    })?;
    if bytes.len() > 8192 {
        return Err(Error::invalid_args(format!(
            "capture_endpoint_file {} exceeds 8192 bytes",
            path.display()
        )));
    }
    let text = String::from_utf8(bytes).map_err(|error| {
        Error::invalid_args(format!(
            "capture_endpoint_file {} is not readable UTF-8: {error}",
            path.display()
        ))
    })?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let candidate = if trimmed.starts_with('{') {
        let parsed: Value = serde_json::from_str(trimmed).map_err(|_| {
            Error::invalid_args(format!(
                "capture_endpoint_file {} is not valid JSON",
                path.display()
            ))
        })?;
        parsed["uri"]
            .as_str()
            .ok_or_else(|| {
                Error::invalid_args(format!(
                    "capture_endpoint_file {} JSON must contain a string \"uri\"",
                    path.display()
                ))
            })?
            .trim()
            .to_owned()
    } else {
        trimmed.to_owned()
    };
    endpoint(&candidate)?;
    Ok(Some(candidate))
}

/// Endpoint hints are process configuration, not a toolkit/app-name rule.
pub fn discover_endpoint(args: &[String]) -> Option<String> {
    let value = |key: &str| {
        args.iter().enumerate().find_map(|(i, arg)| {
            arg.strip_prefix(&format!("{key}="))
                .map(str::to_owned)
                .or_else(|| (arg == key).then(|| args.get(i + 1).cloned()).flatten())
        })
    };
    if let Some(port) = value("--remote-debugging-port").and_then(|p| p.parse::<u16>().ok()) {
        if port != 0 {
            return Some(format!("http://127.0.0.1:{port}/"));
        }
        if let Some(profile) = value("--user-data-dir") {
            let path = std::path::Path::new(&profile).join("DevToolsActivePort");
            if std::fs::metadata(&path).ok()?.len() <= 8192 {
                let text = std::fs::read_to_string(path).ok()?;
                let port = text
                    .lines()
                    .next()?
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p != 0)?;
                return Some(format!("http://127.0.0.1:{port}/"));
            }
        }
    }
    for key in ["--write-service-info", "--vm-service-out-file"] {
        if let Some(path) = value(key)
            && let Ok(Some(uri)) = read_endpoint_file(std::path::Path::new(&path))
        {
            return Some(uri);
        }
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScLbtAAAAABJRU5ErkJggg==";

    async fn server(
        cdp: bool,
        pid: i32,
        count: usize,
        fail: bool,
        inspector: bool,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let url = if cdp {
            format!("http://{address}/")
        } else {
            format!("ws://{address}/token=/ws")
        };
        let task = tokio::spawn(async move {
            if cdp {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 4096];
                let _ = socket.read(&mut request).await.unwrap();
                let body = json!({"webSocketDebuggerUrl":format!("ws://{address}/devtools/browser/fixture")}).to_string();
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = async_tungstenite::tokio::accept_async(socket)
                .await
                .unwrap();
            let mut seen = vec![];
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let method = request["method"].as_str().unwrap();
                seen.push(method.to_owned());
                let result = match method {
                    "SystemInfo.getProcessInfo" => {
                        json!({"processInfo":[{"type":"browser","id":pid}]})
                    }
                    "Target.getTargets" => {
                        json!({"targetInfos":(0..count).map(|i|json!({"type":"page","targetId":i.to_string()})).collect::<Vec<_>>()})
                    }
                    "Target.attachToTarget" => json!({"sessionId":"fixture-session"}),
                    "getVM" => json!({"type":"VM","pid":pid}),
                    "getIsolate" => {
                        json!({"extensionRPCs":["ext.flutter.inspector.getRootWidget","ext.flutter.inspector.getRootWidgetTree","ext.flutter.inspector.getChildren","ext.flutter.inspector.screenshot","ext.flutter.inspector.disposeGroup"]})
                    }
                    "ext.flutter.inspector.getRootWidget" => {
                        json!({"result":{"valueId":"boundary","objectId":"boundary-node"}})
                    }
                    "ext.flutter.inspector.getRootWidgetTree" => {
                        let deep =
                            format!("{}null{}", "{\"children\":[".repeat(200), "]}".repeat(200));
                        let response = format!("{{\"id\":{},\"result\":{deep}}}", request["id"]);
                        socket.send(Message::Text(response.into())).await.unwrap();
                        continue;
                    }
                    "ext.flutter.inspector.getChildren" => {
                        assert_eq!(request["params"]["arg"], "boundary-node");
                        json!({"result":[{"valueId":"root","objectId":"root-node"}]})
                    }
                    "ext.flutter.inspector.screenshot" => {
                        if request["params"]["id"] == "boundary" {
                            json!({"result":null})
                        } else {
                            json!({"result":PNG})
                        }
                    }
                    "ext.flutter.inspector.disposeGroup" => json!({"result":null}),
                    "_flutter.listViews" => {
                        json!({"views":(0..count).map(|i|if inspector {json!({"id":i.to_string(),"isolate":{"id":"isolates/1"}})} else {json!({"id":i.to_string()})}).collect::<Vec<_>>()})
                    }
                    "Page.captureScreenshot" => {
                        assert_eq!(request["params"]["fromSurface"], true);
                        assert_eq!(request["sessionId"], "fixture-session");
                        json!({"data":PNG})
                    }
                    "_flutter.screenshot" => json!({"type":"Screenshot","screenshot":PNG}),
                    _ => panic!("unexpected RPC: {method}"),
                };
                let response = if inspector && method == "_flutter.screenshot" {
                    json!({"id":request["id"],"error":{"code":-32000,"message":"no last layer tree"}})
                } else if fail && matches!(method, "Page.captureScreenshot" | "_flutter.screenshot")
                {
                    json!({"id":request["id"],"error":{"code":-32001,"message":"fixture failure"}})
                } else {
                    json!({"id":request["id"],"result":result})
                };
                if socket
                    .send(Message::Text(response.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            seen
        });
        (url, task)
    }
    pub(crate) async fn vm_failure(pid: i32) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        server(false, pid, 1, true, false).await
    }

    #[tokio::test]
    async fn real_protocol_transports_return_app_pngs_without_system_capture() {
        for cdp in [false, true] {
            let (url, task) = server(cdp, 77, 1, false, false).await;
            let image = capture(77, Some(&url), None, Duration::from_secs(2))
                .await
                .unwrap()
                .unwrap();
            assert!(!image.info.system_recording_indicator);
            assert_eq!(image.info.source, if cdp { "cdp" } else { "vm_service" });
            let methods = task.await.unwrap();
            assert!(
                methods
                    .iter()
                    .any(|m| m.ends_with("screenshot") || m == "Page.captureScreenshot")
            );
        }
    }
    #[tokio::test]
    async fn wrong_identity_ambiguous_views_and_failed_capture_never_fall_back() {
        for (cdp, pid, count, reason) in [
            (true, 78, 1, "internal_identity_mismatch"),
            (false, 78, 1, "internal_identity_mismatch"),
            (true, 77, 2, "internal_capture_ambiguous"),
            (false, 77, 2, "internal_capture_ambiguous"),
        ] {
            let (url, task) = server(cdp, pid, count, false, false).await;
            let error = capture(77, Some(&url), None, Duration::from_secs(2))
                .await
                .err()
                .unwrap();
            assert_eq!(error.details["reason"], reason);
            assert!(
                !task
                    .await
                    .unwrap()
                    .iter()
                    .any(|m| m == "Page.captureScreenshot" || m == "_flutter.screenshot")
            );
        }
        let (url, task) = vm_failure(77).await;
        let error = capture(77, Some(&url), None, Duration::from_secs(2))
            .await
            .err()
            .unwrap();
        assert_eq!(error.details["system_capture_attempted"], false);
        task.await.unwrap();
        assert!(
            capture(77, None, None, Duration::from_secs(1))
                .await
                .unwrap()
                .is_none()
        );
    }
    #[tokio::test]
    async fn advertised_inspector_renders_without_last_layer_tree_and_disposes_refs() {
        let (url, task) = server(false, 77, 1, false, true).await;
        let image = capture(77, Some(&url), None, Duration::from_secs(2))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(image.info.source, "vm_service_inspector");
        let calls = task.await.unwrap();
        assert!(
            calls
                .iter()
                .any(|m| m == "ext.flutter.inspector.disposeGroup")
        );
        assert!(calls.iter().any(|m| m == "_flutter.screenshot"));
    }

    #[tokio::test]
    async fn deep_widget_tree_is_reproduced_but_never_requested_for_capture() {
        let (url, task) = server(false, 77, 1, false, true).await;
        let mut rpc = Rpc::open(&endpoint(&url).unwrap(), true).await.unwrap();
        let error = rpc
            .call("ext.flutter.inspector.getRootWidgetTree", json!({}), None)
            .await
            .unwrap_err();
        assert!(
            error.details["parse_error"]
                .as_str()
                .unwrap()
                .contains("recursion limit exceeded")
        );
        drop(rpc);
        task.await.unwrap();
        let (url, task) = server(false, 77, 1, false, true).await;
        let image = capture(77, Some(&url), None, Duration::from_secs(2))
            .await
            .unwrap()
            .unwrap();
        assert!(!image.info.system_recording_indicator);
        let calls = task.await.unwrap();
        assert!(
            !calls
                .iter()
                .any(|m| m == "ext.flutter.inspector.getRootWidgetTree")
        );
        assert!(
            calls
                .iter()
                .any(|m| m == "ext.flutter.inspector.getChildren")
        );
        assert!(
            calls
                .iter()
                .any(|m| m == "ext.flutter.inspector.disposeGroup")
        );
    }

    #[test]
    fn defaults_never_authorize_system_capture_and_notice_is_explicit() {
        let error = require_system_permission(false).unwrap_err();
        assert_eq!(error.details["reason"], "pixels_unavailable");
        assert_eq!(error.details["system_capture_attempted"], false);
        let allowed = require_system_permission(true).unwrap();
        assert!(allowed.system_recording_indicator);
        assert!(allowed.notice.unwrap().contains("menu bar"));
    }
    #[test]
    fn endpoint_is_loopback_only_and_images_are_validated() {
        for url in [
            "http://example.com",
            "https://127.0.0.1",
            "file:///tmp/a",
            "ws://u:p@127.0.0.1/ws",
        ] {
            assert!(endpoint(url).is_err());
        }
        assert!(endpoint("http://localhost:1234/token=/").is_ok());
        assert!(image(&json!({"data":"not-base64"}), "data", "cdp").is_err());
    }
    #[test]
    fn process_hints_are_generic_and_do_not_guess_runtime_from_names() {
        assert_eq!(
            discover_endpoint(&[
                "arbitrary-program".into(),
                "--remote-debugging-port=9227".into()
            ]),
            Some("http://127.0.0.1:9227/".into())
        );
        assert_eq!(discover_endpoint(&["Flutter Chrome Electron".into()]), None);
    }

    /// Harm if it fails: an `http://127.0.0.1:<port>/<token>/` or trailing-slash
    /// `ws://.../<token>/ws/` Dart VM Service URI appends a duplicate `/ws`,
    /// breaking in-app `_flutter.screenshot` capture and forcing SCStream fallback.
    #[tokio::test]
    async fn http_vm_service_uri_and_trailing_slash_ws_normalize_to_single_ws_path() {
        use async_tungstenite::tungstenite::handshake::server::{Request, Response};

        for make_url in [
            |addr: std::net::SocketAddr| format!("http://{addr}/token=/"),
            |addr: std::net::SocketAddr| format!("ws://{addr}/token=/ws/"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let url = make_url(addr);
            let expect_http_probe = url.starts_with("http://");
            let task = tokio::spawn(async move {
                if expect_http_probe {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let mut req = [0u8; 4096];
                    let _ = sock.read(&mut req).await.unwrap();
                    sock.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                }
                let (sock, _) = listener.accept().await.unwrap();
                let mut ws_path = String::new();
                let mut socket = async_tungstenite::tokio::accept_hdr_async(
                    sock,
                    |req: &Request, resp: Response| {
                        ws_path = req.uri().path().to_owned();
                        Ok(resp)
                    },
                )
                .await
                .unwrap();
                while let Some(Ok(Message::Text(text))) = socket.next().await {
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let result = match request["method"].as_str().unwrap() {
                        "getVM" => json!({"type": "VM", "pid": 88}),
                        "_flutter.listViews" => json!({"views": [{"id": "view-1"}]}),
                        "_flutter.screenshot" => json!({"type": "Screenshot", "screenshot": PNG}),
                        other => panic!("unexpected RPC: {other}"),
                    };
                    let response = json!({"id": request["id"], "result": result});
                    if socket
                        .send(Message::Text(response.to_string().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                ws_path
            });

            let captured = capture(88, Some(&url), None, Duration::from_secs(2))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(captured.info.source, "vm_service");
            assert!(!captured.info.system_recording_indicator);
            let seen_path = task.await.unwrap();
            assert_eq!(seen_path, "/token=/ws", "bad normalized WS path for {url}");
        }
    }

    /// Harm if it fails: `capture_endpoint_file` fails to parse Dart service-info
    /// JSON or plain loopback URLs, or follows leaf/parent symlinks / accepts
    /// non-regular files or remote endpoints.
    #[test]
    fn read_endpoint_file_supports_json_and_plain_url_and_blocks_unsafe_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let missing = root.join("missing.json");
        assert_eq!(read_endpoint_file(&missing).unwrap(), None);
        let missing_parent = root.join("not-created-yet/missing.json");
        assert_eq!(read_endpoint_file(&missing_parent).unwrap(), None);

        let json_file = root.join("vm-service.json");
        std::fs::write(
            &json_file,
            r#"{"uri": "http://127.0.0.1:62291/lKosYCyuKXo=/"}"#,
        )
        .unwrap();
        assert_eq!(
            read_endpoint_file(&json_file).unwrap().as_deref(),
            Some("http://127.0.0.1:62291/lKosYCyuKXo=/")
        );
        assert_eq!(
            discover_endpoint(&[
                "Sample QA".into(),
                format!("--vm-service-out-file={}", json_file.display())
            ])
            .as_deref(),
            Some("http://127.0.0.1:62291/lKosYCyuKXo=/")
        );

        let plain = root.join("uri.txt");
        std::fs::write(&plain, "ws://127.0.0.1:62291/tok=/ws\n").unwrap();
        assert_eq!(
            read_endpoint_file(&plain).unwrap().as_deref(),
            Some("ws://127.0.0.1:62291/tok=/ws")
        );

        let remote = root.join("remote.json");
        std::fs::write(&remote, r#"{"uri": "http://example.com:80/"}"#).unwrap();
        assert!(read_endpoint_file(&remote).is_err());

        let linked = root.join("linked.json");
        std::os::unix::fs::symlink(&json_file, &linked).unwrap();
        assert!(read_endpoint_file(&linked).is_err());

        // Symlinked parent directory escape must be rejected.
        let outside = tempfile::tempdir().unwrap();
        let outside_root = std::fs::canonicalize(outside.path()).unwrap();
        let outside_file = outside_root.join("vm-service.json");
        std::fs::write(
            &outside_file,
            r#"{"uri": "http://127.0.0.1:62291/lKosYCyuKXo=/"}"#,
        )
        .unwrap();
        let linked_parent = root.join("linked-parent");
        std::os::unix::fs::symlink(&outside_root, &linked_parent).unwrap();
        assert!(
            read_endpoint_file(&linked_parent.join("vm-service.json")).is_err(),
            "symlinked parent directory must be rejected"
        );

        // Directory target must be rejected.
        assert!(read_endpoint_file(&root).is_err());

        let big = root.join("big.txt");
        std::fs::write(&big, "a".repeat(9000)).unwrap();
        assert!(read_endpoint_file(&big).is_err());
    }
}
