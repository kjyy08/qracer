use crate::{ax, browser, cdp, config, png, pointer, refs, script, tabs, text};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chromiumoxide::cdp::browser_protocol::log::EventEntryAdded;
use chromiumoxide::cdp::browser_protocol::target::CreateTargetParams;
use chromiumoxide::cdp::js_protocol::runtime::{
    EventConsoleApiCalled, EventExceptionThrown, RemoteObject,
};
use chromiumoxide::{Browser, Page};
use futures_util::StreamExt;
use qracer_core::adapter::{
    ActOutcome, ActRequest, ActTarget, ActionCapability, ActionOp, Adapter, AdapterInfo, Bounds,
    Capabilities, CleanupOutcome, CleanupRequest, FocusPolicy, InputClass, InputMode, Node,
    OwnedProcess, PrepareOutcome, PrepareRequest, Shot, ShotRequest, Snapshot, SnapshotRequest,
    Support, TabReport, TabRequest, TargetIdentity, WindowPoint, WindowRequest,
};
use qracer_core::batch::{ActBatchOutcome, ActBatchRequest, Deliver, Delivery, run_sequence};
use qracer_core::protocol::ADAPTER_PROTOCOL_VERSION;
use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::browser::Launched;
pub use crate::browser::find_browser;
use crate::cdp::call;
pub use crate::config::{Mode, WebAdapterConfig, WebTarget};
use crate::logs::LogBuffer;
use crate::refs::{DocKey, NodeKey, RefTable, RefTarget};
use crate::tabs::TabSet;

mod surfaces;

pub const KIND: &str = "web";

/// Object group for remote objects the adapter creates; released after each call.
const OBJECT_GROUP: &str = "qracer";

const VIEWPORT_TOLERANCE: f64 = 1.0;
const CAPTURE_MIN_REST: std::time::Duration = std::time::Duration::from_millis(25);
const CAPTURE_INTERACTIVE_QUIET: std::time::Duration = std::time::Duration::from_millis(65);
const CAPTURE_POST_ACT_SETTLE: std::time::Duration = std::time::Duration::from_millis(6);
const CAPTURE_INLINE_EXPECT_WINDOW: std::time::Duration = std::time::Duration::from_millis(12);
const CAPTURE_POST_ACT_REFRESH_AGE: std::time::Duration = std::time::Duration::from_millis(220);
const CAPTURE_MAX_DEFER_AGE: std::time::Duration = std::time::Duration::from_millis(340);
const CAPTURE_MAX_ACTIVE_WAIT: std::time::Duration = std::time::Duration::from_millis(60);
const CAPTURE_FRESHNESS_CEILING: std::time::Duration = std::time::Duration::from_millis(400);

/// One adapter per session.
pub struct WebAdapter {
    name: String,
    config: WebAdapterConfig,
    live: tokio::sync::Mutex<Option<Live>>,
    logs: Arc<Mutex<LogBuffer>>,
    capture_gate: Arc<CaptureGate>,
}

/// One `select-text` or `replace-text` on a resolved element.
struct TextJob<'a> {
    page: &'a Page,
    object_id: &'a str,
    element: u32,
    op: ActionOp,
    edit: &'a qracer_core::text_edit::TextEdit,
    human: bool,
    /// The tab comes to the front just before the text goes in.
    needs_foreground: bool,
}

/// The browser connection of a prepared session.
struct Live {
    browser: Browser,
    handler: JoinHandle<()>,
    page: Page,
    target_id: String,
    attached: bool,
    launched: Option<Launched>,
    listeners: Vec<JoinHandle<()>>,
    refs: RefTable,
    last_pointer: Option<WindowPoint>,
    pending_key_releases: Vec<Value>,
    /// The session's first tab and the popups it led to.
    tabs: TabSet,
    /// Tabs whose logs are collected.
    listened: HashSet<String>,
}

impl Drop for Live {
    fn drop(&mut self) {
        for task in &self.listeners {
            task.abort();
        }
        self.handler.abort();
    }
}

/// One frame of the page and the document loaded in it.
#[derive(Debug, Clone)]
struct FrameInfo {
    doc: DocKey,
    parent: Option<String>,
}

impl WebAdapter {
    pub fn new(name: &str, config: Value) -> Result<Self> {
        let config = WebAdapterConfig::from_value(config)?;
        let logs = LogBuffer::new(config.max_log_entries, config.max_log_chars);
        Ok(WebAdapter {
            name: name.to_owned(),
            config,
            live: tokio::sync::Mutex::new(None),
            logs: Arc::new(Mutex::new(logs)),
            capture_gate: Arc::new(CaptureGate::new()),
        })
    }

    pub fn capabilities(&self) -> Capabilities {
        capabilities(self.config.mode, self.config.input)
    }

    fn note(&self, note: Value) {
        self.logs.lock().expect("log lock").note(note);
    }

    /// Runs `work` within the operation time limit.
    async fn limited<T>(
        &self,
        what: &str,
        work: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        match tokio::time::timeout(self.config.timeout(), work).await {
            Ok(result) => result,
            Err(_) => Err(cdp::timeout(what, self.config.timeout())),
        }
    }

    async fn new_tab(&self, browser: &Browser) -> Result<Page> {
        let mut params = CreateTargetParams::new("about:blank");
        if self.config.mode == Mode::Connect {
            params.background = Some(true);
        }
        match tokio::time::timeout(self.config.launch_timeout(), browser.new_page(params)).await {
            Ok(Ok(page)) => Ok(page),
            Ok(Err(error)) => Err(Error::adapter_failed(format!("cannot open a tab: {error}"))
                .with_details(json!({"reason": "new_tab_failed"}))),
            Err(_) => Err(cdp::timeout("opening a tab", self.config.launch_timeout())),
        }
    }

    async fn attach(&self, browser: &Browser, url: &str, prefix: bool) -> Result<Page> {
        let pages = self.page_list(browser).await?;
        let id = tabs::pick(&pages, url, prefix)?.id.clone();
        self.page_of(browser, &id, &format!("attaching to the page {url}"))
            .await
    }

    async fn open(&self, target: &WebTarget) -> Result<(Live, TargetIdentity)> {
        let (launched, endpoint) = match self.config.mode {
            Mode::Launch => {
                let (launched, ws) = browser::launch(&self.config).await?;
                (Some(launched), ws)
            }
            Mode::Connect => (
                None,
                self.config.cdp_url.clone().expect("checked by the config"),
            ),
        };
        // From here on, a failure must give back what was started: end the
        // browser's process group and remove its profile (never sent
        // Browser.close, so without the grace period).
        let (browser, handler) = match browser::connect(&endpoint, &self.config).await {
            Ok(pair) => pair,
            Err(error) => {
                if let Some(mut launched) = launched {
                    launched.shutdown(false).await;
                }
                return Err(error);
            }
        };
        // Pages open before the session's tab are never taken as its popups,
        // even when the browser names that tab as their opener.
        let before = match self.page_list(&browser).await {
            Ok(pages) => pages.into_iter().map(|page| page.id).collect::<Vec<_>>(),
            Err(error) => {
                handler.abort();
                if let Some(mut launched) = launched {
                    launched.shutdown(false).await;
                }
                return Err(error);
            }
        };
        let opened = match target {
            WebTarget::Attach(url) => self.attach(&browser, url, true).await.map(|p| (p, true)),
            WebTarget::Open(_) => match self.new_tab(&browser).await {
                Ok(page) => Ok((page, false)),
                Err(error) if self.config.mode == Mode::Connect && error.code != ErrorCode::Timeout => {
                    self.attach(&browser, target.url(), false)
                        .await
                        .map(|page| (page, true))
                        .map_err(|attach| {
                            let mut details = attach.details.clone();
                            details["new_tab_error"] = json!(error.message);
                            Error::adapter_failed(format!(
                                "{}; no page of the browser has that URL either ({}). Pass --target attach=<URL> to use a page that is already open",
                                error.message, attach.message
                            ))
                            .with_details(details)
                        })
                }
                Err(error) => Err(error),
            },
        };
        let (page, attached) = match opened {
            Ok(pair) => pair,
            Err(error) => {
                handler.abort();
                if let Some(mut launched) = launched {
                    launched.shutdown(false).await;
                }
                return Err(error);
            }
        };
        let target_id = page.target_id().as_ref().to_owned();
        let tabs = TabSet::new(&target_id, before, launched.is_none());
        let listened = HashSet::from([target_id.clone()]);
        let mut live = Live {
            browser,
            handler,
            page,
            target_id,
            attached,
            launched,
            listeners: Vec::new(),
            refs: RefTable::default(),
            last_pointer: None,
            pending_key_releases: Vec::new(),
            tabs,
            listened,
        };
        match self.start(&mut live, target.url()).await {
            Ok(identity) => Ok((live, identity)),
            Err(error) => {
                self.close(live).await;
                Err(error)
            }
        }
    }

    /// Subscribes to page logs and navigates to `url`.
    async fn start(&self, live: &mut Live, url: &str) -> Result<TargetIdentity> {
        live.listeners = self.listen(&live.page, false).await?;
        let navigation = async {
            if live.attached {
                return Ok(Ok(()));
            }
            tokio::time::timeout(self.config.launch_timeout(), live.page.goto(url))
                .await
                .map(|done| done.map(drop))
        };
        match navigation.await {
            Err(_) => {
                return Err(cdp::timeout(
                    &format!("loading {url}"),
                    self.config.launch_timeout(),
                ));
            }
            Ok(Err(error)) => {
                return Err(Error::adapter_failed(format!("cannot load {url}: {error}"))
                    .with_details(json!({"reason": "navigation_failed", "url": url})));
            }
            Ok(Ok(_)) => {}
        }
        let current = live
            .page
            .url()
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| url.to_owned());
        let version = cdp::call_browser(
            &live.browser,
            self.config.timeout(),
            "Browser.getVersion",
            json!({}),
        )
        .await
        .ok()
        .and_then(|v| v["product"].as_str().map(str::to_owned));
        Ok(TargetIdentity {
            identity: current,
            version,
        })
    }

    /// Collects the page's logs. `redact` drops query, fragment and user
    /// info from the URLs recorded, as tab listings do: popups often carry
    /// sign-in tokens there.
    async fn listen(&self, page: &Page, redact: bool) -> Result<Vec<JoinHandle<()>>> {
        let subscribe = |error: chromiumoxide::error::CdpError| {
            Error::adapter_failed(format!("cannot subscribe to page events: {error}"))
        };
        let mut console = page
            .event_listener::<EventConsoleApiCalled>()
            .await
            .map_err(subscribe)?;
        let mut exceptions = page
            .event_listener::<EventExceptionThrown>()
            .await
            .map_err(subscribe)?;
        let mut entries = page
            .event_listener::<EventEntryAdded>()
            .await
            .map_err(subscribe)?;
        let logs = Arc::clone(&self.logs);
        let console_task = tokio::spawn(async move {
            while let Some(event) = console.next().await {
                let level = serde_json::to_value(&event.r#type)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "log".to_owned());
                let text = event
                    .args
                    .iter()
                    .map(remote_text)
                    .collect::<Vec<_>>()
                    .join(" ");
                logs.lock()
                    .expect("log lock")
                    .push_console("console", &level, &text, None);
            }
        });
        let logs = Arc::clone(&self.logs);
        let exception_task = tokio::spawn(async move {
            while let Some(event) = exceptions.next().await {
                let details = &event.exception_details;
                let text = details
                    .exception
                    .as_ref()
                    .and_then(|e| e.description.clone())
                    .unwrap_or_else(|| details.text.clone());
                let url = log_url(details.url.as_deref(), redact);
                logs.lock().expect("log lock").push_page_error(
                    &text,
                    url.as_deref(),
                    Some(details.line_number),
                );
            }
        });
        let logs = Arc::clone(&self.logs);
        let entry_task = tokio::spawn(async move {
            while let Some(event) = entries.next().await {
                let entry = &event.entry;
                let level = serde_json::to_value(&entry.level)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "info".to_owned());
                let url = log_url(entry.url.as_deref(), redact);
                logs.lock().expect("log lock").push_console(
                    "browser",
                    &level,
                    &entry.text,
                    url.as_deref(),
                );
            }
        });
        Ok(vec![console_task, exception_task, entry_task])
    }

    /// Gives back everything the session holds. Never fails; returns what was released.
    async fn close(&self, mut live: Live) -> Vec<String> {
        let mut released = Vec::new();
        if let Err(error) = self.release_keys(&mut live).await {
            self.logs.lock().expect("log lock").note(json!({
                "key_release_failed": error.message,
                "pending_key_releases": live.pending_key_releases,
            }));
        }
        for task in live.listeners.drain(..) {
            task.abort();
        }
        let limit = self.config.timeout().min(std::time::Duration::from_secs(5));
        let first = live.tabs.get(0).id.clone();
        // Popups are the session's only in a browser it launched, and that
        // browser is closed whole; in a shared browser no popup is closed.
        match live.launched.take() {
            Some(mut launched) => {
                // Ask Chrome to quit; the process group is ended either way.
                let _ = cdp::call_browser(&live.browser, limit, "Browser.close", json!({})).await;
                live.handler.abort();
                released.extend(launched.shutdown(true).await);
            }
            None if live.attached => {
                live.handler.abort();
                released.push(format!("page {first} (attached; left open)"));
                released.push(format!(
                    "connection to {}",
                    self.config.cdp_url.as_deref().unwrap_or("the browser")
                ));
            }
            None => {
                let closed = cdp::call_browser(
                    &live.browser,
                    limit,
                    "Target.closeTarget",
                    json!({"targetId": first}),
                )
                .await;
                released.push(match closed {
                    Ok(_) => format!("tab {first}"),
                    Err(error) => format!("tab {first} (not closed: {})", error.message),
                });
                live.handler.abort();
                released.push(format!(
                    "connection to {}",
                    self.config.cdp_url.as_deref().unwrap_or("the browser")
                ));
            }
        }
        released
    }

    async fn frames(&self, page: &Page) -> Result<Vec<FrameInfo>> {
        let tree = call(page, self.config.timeout(), "Page.getFrameTree", json!({})).await?;
        let mut frames = Vec::new();
        let mut queue = vec![&tree["frameTree"]];
        while let Some(node) = queue.pop() {
            let frame = &node["frame"];
            if let (Some(id), Some(loader)) = (frame["id"].as_str(), frame["loaderId"].as_str()) {
                frames.push(FrameInfo {
                    doc: DocKey {
                        frame_id: id.to_owned(),
                        loader_id: loader.to_owned(),
                    },
                    parent: frame["parentId"].as_str().map(str::to_owned),
                });
            }
            if let Some(children) = node["childFrames"].as_array() {
                // Reverse so that popping keeps document order.
                queue.extend(children.iter().rev());
            }
        }
        if frames.is_empty() {
            return Err(Error::adapter_failed("the page has no main frame"));
        }
        Ok(frames)
    }

    async fn take_snapshot(&self, live: &mut Live, req: &SnapshotRequest) -> Result<Snapshot> {
        let page = live.page.clone();
        let frames = self.frames(&page).await?;
        let docs: HashSet<DocKey> = frames.iter().map(|f| f.doc.clone()).collect();
        live.refs.begin(req.generation, &docs);
        let mut budget = req
            .max_nodes
            .map_or(self.config.max_nodes, |n| n.min(self.config.max_nodes))
            .max(1) as usize;
        let mut truncated = false;
        let mut root: Option<Node> = None;
        let mut skipped = Vec::new();
        for frame in &frames {
            // A child frame is converted only under its iframe element, so
            // find that element first: frames come parent first, and a frame
            // whose iframe is not in the snapshot (for example inside an
            // aria-hidden subtree) is skipped before it uses up the node
            // budget or numbers elements that no tree shows.
            let owner = match &frame.parent {
                None => None,
                Some(parent) => {
                    let owner = self.frame_owner(&page, &frame.doc.frame_id).await;
                    let parent_doc = frames.iter().find(|f| &f.doc.frame_id == parent);
                    let element = match (owner, parent_doc) {
                        (Some(owner), Some(parent)) => live.refs.element_of(&parent.doc, owner),
                        _ => None,
                    };
                    if element.is_none() {
                        skipped.push(json!({
                            "frame_id": frame.doc.frame_id,
                            "reason": "its iframe element is not in the snapshot",
                        }));
                        continue;
                    }
                    element
                }
            };
            let nodes = call(
                &page,
                self.config.timeout(),
                "Accessibility.getFullAXTree",
                json!({"frameId": frame.doc.frame_id}),
            )
            .await;
            let nodes: Vec<ax::AxNodeRaw> = match nodes {
                Ok(value) => serde_json::from_value(value["nodes"].clone()).map_err(|e| {
                    Error::adapter_failed(format!("unexpected accessibility tree: {e}"))
                })?,
                Err(error) if frame.parent.is_some() && error.code != ErrorCode::Timeout => {
                    // Typically a cross-origin (out-of-process) iframe.
                    skipped.push(json!({"frame_id": frame.doc.frame_id, "reason": error.message}));
                    continue;
                }
                Err(error) => return Err(error),
            };
            let converted = ax::convert(&nodes, &frame.doc, &mut live.refs, &mut budget);
            truncated |= converted.truncated;
            let Some(tree) = converted.root else { continue };
            let attached = match (&mut root, owner) {
                (None, None) => {
                    root = Some(tree);
                    true
                }
                (Some(main), Some(element)) => ax::attach(main, element, tree),
                _ => true,
            };
            if !attached {
                skipped.push(json!({
                    "frame_id": frame.doc.frame_id,
                    "reason": "its iframe element is not in the snapshot",
                }));
            }
        }
        if !skipped.is_empty() {
            self.note(json!({"frames_skipped": skipped}));
        }
        let mut root =
            root.ok_or_else(|| Error::adapter_failed("the page has no accessibility tree"))?;
        crate::sensitive::mark(
            &page,
            self.config.timeout(),
            &live.refs,
            req.generation,
            &mut root,
        )
        .await;
        Ok(Snapshot {
            root,
            truncated,
            state: None,
        })
    }

    async fn frame_owner(&self, page: &Page, frame_id: &str) -> Option<i64> {
        call(
            page,
            self.config.timeout(),
            "DOM.getFrameOwner",
            json!({"frameId": frame_id}),
        )
        .await
        .ok()?["backendNodeId"]
            .as_i64()
    }

    /// Checks that `element` of `generation` still exists and returns its DOM
    /// node and a remote object for it.
    async fn resolve(
        &self,
        live: &Live,
        generation: u64,
        element: u32,
    ) -> Result<(RefTarget, i64, String)> {
        let target = live.refs.resolve(generation, element)?.clone();
        let NodeKey::Dom(backend) = target.node else {
            return Err(Error::invalid_args(format!(
                "e{element} is not backed by a DOM node (for example generated text); use its parent element"
            )));
        };
        let frames = self.frames(&live.page).await?;
        let docs: HashSet<DocKey> = frames.into_iter().map(|f| f.doc).collect();
        refs::check_document(&target, &docs)?;
        let resolved = call(
            &live.page,
            self.config.timeout(),
            "DOM.resolveNode",
            json!({"backendNodeId": backend, "objectGroup": OBJECT_GROUP}),
        )
        .await
        .map_err(|error| {
            if cdp::is_missing_node(&error) {
                refs::stale(format!("e{element} no longer exists in the page"))
                    .with_details(json!({"reason": "detached"}))
            } else {
                error
            }
        })?;
        let object_id = resolved["object"]["objectId"]
            .as_str()
            .ok_or_else(|| {
                refs::stale(format!("e{element} no longer exists in the page"))
                    .with_details(json!({"reason": "detached"}))
            })?
            .to_owned();
        Ok((target, backend, object_id))
    }

    /// Runs the element function for `op` and maps its answer.
    async fn run_on_element(
        &self,
        page: &Page,
        object_id: &str,
        element: u32,
        op: &str,
        value: Option<&str>,
    ) -> Result<Value> {
        let answer = self
            .call_function(
                page,
                object_id,
                element,
                script::ELEMENT_FUNCTION,
                op,
                value,
            )
            .await?;
        script::outcome(element, &answer)
    }

    /// Runs `function` on the element and returns its answer by value.
    async fn call_function(
        &self,
        page: &Page,
        object_id: &str,
        element: u32,
        function: &str,
        op: &str,
        value: Option<&str>,
    ) -> Result<Value> {
        let answer = call(
            page,
            self.config.timeout(),
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "functionDeclaration": function,
                "arguments": [{"value": op}, {"value": value}],
                "returnByValue": true,
                "awaitPromise": false,
            }),
        )
        .await?;
        if let Some(exception) = answer.get("exceptionDetails") {
            // The exception text can quote page content, so text actions
            // keep only that it threw.
            let text = if function == text::TEXT_FUNCTION {
                "script error"
            } else {
                exception["exception"]["description"]
                    .as_str()
                    .or_else(|| exception["text"].as_str())
                    .unwrap_or("script error")
            };
            return Err(Error::adapter_failed(format!(
                "e{element}: the page threw while running {op}: {text}"
            )));
        }
        Ok(answer["result"]["value"].clone())
    }

    async fn release(&self, page: &Page) {
        let _ = call(
            page,
            self.config.timeout(),
            "Runtime.releaseObjectGroup",
            json!({"objectGroup": OBJECT_GROUP}),
        )
        .await;
    }

    /// Center of the element in the main frame's viewport, in CSS pixels.
    async fn quad(&self, page: &Page, backend: i64, element: u32) -> Result<(f64, f64, f64, f64)> {
        let quads = call(
            page,
            self.config.timeout(),
            "DOM.getContentQuads",
            json!({"backendNodeId": backend}),
        )
        .await?;
        let quad: Vec<f64> = quads["quads"][0]
            .as_array()
            .map(|q| q.iter().filter_map(Value::as_f64).collect())
            .unwrap_or_default();
        if quad.len() != 8 {
            return Err(
                Error::adapter_failed(format!("e{element} has no box on screen"))
                    .with_details(json!({"reason": "hidden"})),
            );
        }
        let xs = [quad[0], quad[2], quad[4], quad[6]];
        let ys = [quad[1], quad[3], quad[5], quad[7]];
        let left = xs.iter().copied().fold(f64::INFINITY, f64::min);
        let right = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let top = ys.iter().copied().fold(f64::INFINITY, f64::min);
        let bottom = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        Ok((left, top, right - left, bottom - top))
    }

    async fn act_on(&self, live: &mut Live, req: &ActRequest) -> Result<ActOutcome> {
        // Everything that can be refused is refused before the element is
        // touched (scrolled, focused) or the tab is brought forward.
        let declared = self
            .capabilities()
            .actions
            .get(&req.op)
            .copied()
            .ok_or_else(|| Error::new(ErrorCode::Unsupported, "unsupported action"))?;
        if declared.needs_foreground && req.focus_policy != FocusPolicy::AllowForeground {
            return Err(Error::new(
                ErrorCode::FocusRequired,
                format!(
                    "the {} action needs the tab in the foreground; pass --allow-foreground to permit it",
                    req.op.as_str()
                ),
            )
            .with_details(json!({
                "op": req.op,
                "input_class": declared.input_class,
                "needs_foreground": true,
            })));
        }
        if req.op == ActionOp::Key {
            script::key_chord(req.value.as_deref().unwrap_or_default())?;
        }
        if req.op.takes_point() {
            return self.pointer_act(live, req, declared).await;
        }
        if matches!(req.op, ActionOp::SelectText | ActionOp::ReplaceText) {
            return self.text_act(live, req, declared).await;
        }
        if req.input == InputMode::Human && declared.human.is_some() {
            return self.human_act(live, req).await;
        }
        let (_, _, object_id) = self.resolve(live, req.generation, req.element()?).await?;
        let page = live.page.clone();
        let result = async {
            let detail = self
                .run_on_element(
                    &page,
                    &object_id,
                    req.element()?,
                    script::op_name(req.op),
                    req.value.as_deref(),
                )
                .await?;
            let mut foreground_switched = false;
            if declared.input_class == InputClass::TargetedInput {
                if declared.needs_foreground {
                    // Only reached with --allow-foreground (checked above).
                    call(&page, self.config.timeout(), "Page.bringToFront", json!({})).await?;
                    foreground_switched = true;
                }
                self.dispatch_input(live, req).await?;
            }
            Ok(ActOutcome {
                input_class: declared.input_class,
                foreground_switched,
                focus_change_observed: None,
                detail,
                state: None,
                verification: None,
                input_path: Some(reported_input_path(declared.input_class, req.op, req.input)),
                fallback_reason: None,
            })
        }
        .await;
        self.release(&page).await;
        result
    }

    /// `select-text` and `replace-text` (see `text`). Everything that can be
    /// refused is refused before the selection changes; after text has gone
    /// in, a mismatch is reported as dispatched and never retried.
    async fn text_act(
        &self,
        live: &mut Live,
        req: &ActRequest,
        declared: ActionCapability,
    ) -> Result<ActOutcome> {
        let edit = qracer_core::text_edit::TextEdit::parse(req.op, req.value.as_deref())?;
        let human = req.input == InputMode::Human;
        if req.op == ActionOp::ReplaceText && human && !req.fallback {
            return Err(Error::adapter_failed(
                "replace-text selects through the DOM, and --no-fallback forbids that",
            )
            .with_details(
                json!({"reason": "human_path_unavailable", "cause": "selection_is_semantic"}),
            )
            .before_dispatch());
        }
        let element = req.element()?;
        let (_, _, object_id) = self.resolve(live, req.generation, element).await?;
        let page = live.page.clone();
        let job = TextJob {
            page: &page,
            object_id: &object_id,
            element,
            op: req.op,
            edit: &edit,
            human,
            needs_foreground: declared.needs_foreground,
        };
        let result = self.text_steps(live, job).await;
        self.release(&page).await;
        let (detail, foreground_switched) = result?;
        Ok(ActOutcome {
            input_class: declared.input_class,
            foreground_switched,
            focus_change_observed: None,
            detail,
            state: None,
            verification: Some(qracer_core::adapter::Verification::verified(
                "value_read_back",
            )),
            input_path: Some(InputMode::Semantic),
            fallback_reason: (req.op == ActionOp::ReplaceText && human)
                .then(|| "selection_by_dom".to_owned()),
        })
    }

    /// The steps of `text_act`; returns the detail and whether the tab was
    /// brought to the front.
    async fn text_steps(&self, live: &mut Live, job: TextJob<'_>) -> Result<(Value, bool)> {
        let TextJob {
            page,
            object_id,
            element,
            op,
            edit,
            human,
            needs_foreground,
        } = job;
        let started = std::time::Instant::now();
        // Visibility, enabled state and what covers it, as for type-text.
        self.run_on_element(page, object_id, element, script::op_name(op), None)
            .await
            .map_err(Error::before_dispatch)?;
        let read = |op: &'static str, value: Option<String>| async move {
            let answer = self
                .call_function(
                    page,
                    object_id,
                    element,
                    text::TEXT_FUNCTION,
                    op,
                    value.as_deref(),
                )
                .await?;
            if answer["ok"] == true {
                Ok(answer["detail"].clone())
            } else {
                Err(text::page_refusal(element, &answer))
            }
        };
        let field =
            text::Field::from_detail(&read("read", None).await.map_err(Error::before_dispatch)?)?;
        let (range, delivery) = text::plan(edit, &field, human)?;
        let selected = read("select", Some(text::select_argument(edit, &field, range)))
            .await
            .map_err(Error::before_dispatch)?;
        let select_ms = started.elapsed().as_millis();
        let mut detail = json!({
            "selection": selected["selection"],
            "range_utf16": {"start": range.start, "length": range.len},
        });
        let Some(delivery) = delivery else {
            detail["verified"] = json!(true);
            detail["read_back"] = json!("matched");
            detail["timing_ms"] = json!({"select": select_ms});
            return Ok((detail, false));
        };
        // Only now, with every refusal behind it and right before the text
        // goes in (connect mode with --allow-foreground, checked by the
        // caller).
        if needs_foreground {
            call(page, self.config.timeout(), "Page.bringToFront", json!({})).await?;
        }
        let expected = qracer_core::text_edit::splice(
            &field.content,
            range,
            edit.with.as_deref().unwrap_or_default(),
        );
        let sending = std::time::Instant::now();
        let limit = self.config.timeout();
        let sent = match &delivery {
            text::Delivery::Keys(with) => {
                let mut sent = Ok(());
                for press in script::text_key_events(with) {
                    sent =
                        dispatch_key_events(&mut live.pending_key_releases, vec![press], |event| {
                            call(page, limit, "Input.dispatchKeyEvent", event)
                        })
                        .await;
                    if sent.is_err() {
                        break;
                    }
                }
                sent
            }
            text::Delivery::Backspace => {
                let presses = script::key_chord("Backspace")?;
                dispatch_key_events(&mut live.pending_key_releases, presses, |event| {
                    call(page, limit, "Input.dispatchKeyEvent", event)
                })
                .await
            }
            text::Delivery::Insert(with) => {
                call(page, limit, "Input.insertText", json!({"text": with}))
                    .await
                    .map(|_| ())
            }
            text::Delivery::Delete => read("delete", None).await.map(|_| ()),
        };
        detail["text_delivery"] = json!(delivery.name());
        if let Err(mut error) = sent {
            // Some of the text may already be in the field.
            error.details = json!({
                "reason": "text_input_interrupted",
                "action_dispatched": true,
                "phase": "partial_action",
                "retry": "observe_only",
                "text_delivery": delivery.name(),
            });
            error.message =
                "the text input was interrupted; observe the field, do not resend".into();
            return Err(error);
        }
        let input_ms = sending.elapsed().as_millis();
        let verifying = std::time::Instant::now();
        let hard = std::time::Instant::now() + std::time::Duration::from_secs(10).min(limit / 2);
        let settle = std::time::Duration::from_millis(1_000);
        let mut deadline = std::time::Instant::now() + settle;
        let mut last: Option<String> = None;
        loop {
            let now = read("read", None)
                .await
                .ok()
                .and_then(|d| d["content"].as_str().map(str::to_owned));
            if now.as_deref() == Some(expected.as_str()) {
                break;
            }
            if now != last {
                deadline = (std::time::Instant::now() + settle).min(hard);
                last = now;
            }
            if std::time::Instant::now() >= deadline {
                return Err(text::not_verified(
                    &delivery,
                    last.as_ref().map(|l| *l == field.content),
                ));
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
        detail["verified"] = json!(true);
        detail["read_back"] = json!("matched");
        detail["timing_ms"] = json!({
            "select": select_ms,
            "input": input_ms,
            "verify": verifying.elapsed().as_millis(),
        });
        Ok((detail, needs_foreground))
    }

    /// `press`, `toggle` and `focus` as a person does them: the same
    /// visibility and hit-test checks, then pointer moves to the element's
    /// center, a press and a release.
    async fn human_act(&self, live: &mut Live, req: &ActRequest) -> Result<ActOutcome> {
        let element = req.element()?;
        let (_, backend, object_id) = self.resolve(live, req.generation, element).await?;
        let page = live.page.clone();
        let check = match req.op {
            ActionOp::Toggle => "toggle-target",
            _ => "click",
        };
        let checked = self
            .run_on_element(&page, &object_id, element, check, None)
            .await;
        self.release(&page).await;
        let mut detail = checked?;
        let (x, y, width, height) = self.quad(&page, backend, element).await?;
        let at = WindowPoint {
            x: x + width / 2.0,
            y: y + height / 2.0,
        };
        let mut events = pointer::approach(live.last_pointer, at);
        events.extend(pointer::events(
            ActionOp::Click,
            at,
            None,
            None,
            &Bounds::default(),
        )?);
        let started = std::time::Instant::now();
        let mut recorded = Vec::new();
        for event in &events {
            let mut entry = event.clone();
            entry["t_ms"] = json!(started.elapsed().as_millis() as u64);
            entry["monotonic_ms"] = json!(qracer_core::adapter::monotonic_ms());
            recorded.push(entry);
            call(
                &page,
                self.config.timeout(),
                "Input.dispatchMouseEvent",
                event.clone(),
            )
            .await?;
        }
        live.last_pointer = Some(at);
        detail["at"] = json!(at);
        detail["events"] = json!(events);
        detail["pointer_events"] = json!(recorded);
        detail["delivery"] = json!(
            "Input.dispatchMouseEvent moves, press and release to this tab only; the OS pointer does not move"
        );
        Ok(ActOutcome {
            input_class: InputClass::TargetedInput,
            foreground_switched: false,
            focus_change_observed: None,
            detail,
            state: None,
            verification: None,
            input_path: Some(InputMode::Human),
            fallback_reason: None,
        })
    }

    async fn viewport(&self, page: &Page) -> Result<Bounds> {
        let metrics = call(
            page,
            self.config.timeout(),
            "Page.getLayoutMetrics",
            json!({}),
        )
        .await?;
        Ok(viewport_bounds(&metrics["cssLayoutViewport"]))
    }

    async fn pointer_act(
        &self,
        live: &mut Live,
        req: &ActRequest,
        declared: ActionCapability,
    ) -> Result<ActOutcome> {
        let page = live.page.clone();
        let what = req.op.as_str();
        let (at, mut detail) = match req.target {
            ActTarget::Element { element } => {
                let (_, backend, object_id) = self.resolve(live, req.generation, element).await?;
                let checked = self
                    .run_on_element(&page, &object_id, element, script::op_name(req.op), None)
                    .await;
                self.release(&page).await;
                let detail = checked?;
                let (x, y, width, height) = self.quad(&page, backend, element).await?;
                let at = WindowPoint {
                    x: x + width / 2.0,
                    y: y + height / 2.0,
                };
                (at, detail)
            }
            ActTarget::Point { point } => {
                let current = self.viewport(&page).await?;
                if current.moved_from(&point.window, VIEWPORT_TOLERANCE) {
                    return Err(Error::new(
                        ErrorCode::StaleRef,
                        "the page scrolled or the viewport changed size since the screenshot; take a new screenshot",
                    )
                    .with_details(json!({
                        "reason": "window_moved",
                        "window": current,
                        "shot_window": point.window,
                    })));
                }
                let at = WindowPoint {
                    x: point.x,
                    y: point.y,
                };
                (at, json!({}))
            }
        };
        let viewport = self.viewport(&page).await?;
        let points: Vec<WindowPoint> = [Some(at), req.to].into_iter().flatten().collect();
        if let Some(point) = pointer::outside(&viewport, &points) {
            return Err(Error::adapter_failed(format!(
                "{what}: ({}, {}) is outside the viewport ({} x {} CSS pixels)",
                point.x, point.y, viewport.w, viewport.h
            ))
            .with_details(
                json!({"reason": "point_outside_window", "point": point, "viewport": viewport}),
            ));
        }
        let mut events = if req.input == InputMode::Human {
            pointer::approach(live.last_pointer, at)
        } else {
            Vec::new()
        };
        events.extend(pointer::events(req.op, at, req.to, req.scroll, &viewport)?);
        let mut foreground_switched = false;
        if declared.needs_foreground {
            call(&page, self.config.timeout(), "Page.bringToFront", json!({})).await?;
            foreground_switched = true;
        }
        let started = std::time::Instant::now();
        let mut recorded = Vec::new();
        for event in &events {
            let mut entry = event.clone();
            entry["t_ms"] = json!(started.elapsed().as_millis() as u64);
            entry["monotonic_ms"] = json!(qracer_core::adapter::monotonic_ms());
            recorded.push(entry);
            call(
                &page,
                self.config.timeout(),
                "Input.dispatchMouseEvent",
                event.clone(),
            )
            .await?;
        }
        live.last_pointer = Some(req.to.filter(|_| req.op == ActionOp::Drag).unwrap_or(at));
        detail["at"] = json!(at);
        detail["viewport"] = json!(viewport);
        detail["events"] = json!(events.len());
        detail["pointer_events"] = json!(recorded);
        detail["delivery"] =
            json!("Input.dispatchMouseEvent to this tab only; the OS pointer does not move");
        if let Some(to) = req.to.filter(|_| req.op == ActionOp::Drag) {
            detail["to"] = json!(to);
        }
        if req.op == ActionOp::Scroll {
            let (dx, dy) = pointer::scroll_delta(req.scroll, &viewport);
            detail["scroll"] = json!({"dx": dx, "dy": dy});
        }
        Ok(ActOutcome {
            input_class: declared.input_class,
            foreground_switched,
            focus_change_observed: None,
            detail,
            state: None,
            verification: None,
            input_path: Some(InputMode::Human),
            fallback_reason: None,
        })
    }

    async fn release_keys(&self, live: &mut Live) -> Result<()> {
        let page = &live.page;
        let limit = self.config.timeout().min(std::time::Duration::from_secs(2));
        tokio::time::timeout(
            limit,
            release_key_events(&mut live.pending_key_releases, |event| {
                call(page, limit, "Input.dispatchKeyEvent", event)
            }),
        )
        .await
        .map_err(|_| cdp::timeout("releasing keyboard input", limit))?
    }

    async fn dispatch_input(&self, live: &mut Live, req: &ActRequest) -> Result<()> {
        let limit = self.config.timeout();
        let page = &live.page;
        match req.op {
            ActionOp::TypeText if req.input == InputMode::Human => {
                for (down, up) in script::text_key_events(req.value.as_deref().unwrap_or_default())
                {
                    dispatch_key_events(
                        &mut live.pending_key_releases,
                        vec![(down, up)],
                        |event| call(page, limit, "Input.dispatchKeyEvent", event),
                    )
                    .await?;
                }
            }
            ActionOp::TypeText => {
                let text = req.value.clone().unwrap_or_default();
                call(page, limit, "Input.insertText", json!({"text": text})).await?;
            }
            ActionOp::Key => {
                let presses = script::key_chord(req.value.as_deref().unwrap_or_default())?;
                dispatch_key_events(&mut live.pending_key_releases, presses, |event| {
                    call(page, limit, "Input.dispatchKeyEvent", event)
                })
                .await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn shoot(
        &self,
        live: &mut Live,
        req: &ShotRequest,
        stage: &std::sync::atomic::AtomicU8,
    ) -> Result<Shot> {
        let page = live.page.clone();
        let mut clip = None;
        let mut region = None;
        stage.store(
            ShotStage::ElementResolve as u8,
            std::sync::atomic::Ordering::Relaxed,
        );
        if let Some(element) = req.element {
            let generation = live_generation(live, element)?;
            let (_, backend, object_id) = self.resolve(live, generation, element).await?;
            let checked = self
                .run_on_element(&page, &object_id, element, "shot", None)
                .await;
            self.release(&page).await;
            checked?;
            let (x, y, width, height) = self.quad(&page, backend, element).await?;
            if width < 1.0 || height < 1.0 {
                return Err(Error::adapter_failed(format!("e{element} has no area"))
                    .with_details(json!({"reason": "zero_size"})));
            }
            stage.store(
                ShotStage::LayoutMetrics as u8,
                std::sync::atomic::Ordering::Relaxed,
            );
            let metrics = call(
                &page,
                self.config.timeout(),
                "Page.getLayoutMetrics",
                json!({}),
            )
            .await?;
            let viewport = &metrics["cssLayoutViewport"];
            region = Some(Bounds {
                x,
                y,
                w: width,
                h: height,
            });
            clip = Some(json!({
                "x": x + viewport["pageX"].as_f64().unwrap_or(0.0),
                "y": y + viewport["pageY"].as_f64().unwrap_or(0.0),
                "width": width,
                "height": height,
                "scale": 1,
            }));
        }
        stage.store(
            ShotStage::CaptureScreenshot as u8,
            std::sync::atomic::Ordering::Relaxed,
        );
        let params = shot_capture_params(clip);
        let captured = call(
            &page,
            self.config.timeout(),
            "Page.captureScreenshot",
            params,
        )
        .await?;
        let data = captured["data"].as_str().unwrap_or_default();
        let bytes = decode_base64(data)?;
        let (width, height) = png::dimensions(&bytes)?;
        std::fs::write(&req.dest, &bytes).map_err(|e| {
            Error::adapter_failed(format!("cannot write {}: {e}", req.dest.display()))
        })?;
        tracing::debug!(width, height, "screenshot");
        stage.store(
            ShotStage::ViewportMetrics as u8,
            std::sync::atomic::Ordering::Relaxed,
        );
        let window = self.viewport(&page).await?;
        stage.store(
            ShotStage::DevicePixelRatio as u8,
            std::sync::atomic::Ordering::Relaxed,
        );
        let ratio = call(
            &page,
            self.config.timeout(),
            "Runtime.evaluate",
            json!({"expression": "window.devicePixelRatio", "returnByValue": true}),
        )
        .await?;
        let scale = ratio["result"]["value"]
            .as_f64()
            .filter(|r| *r > 0.0)
            .or_else(|| {
                let across = region.map_or(window.w, |r| r.w);
                (across > 0.0).then(|| f64::from(width) / across)
            });
        Ok(Shot {
            capture: Some(qracer_core::adapter::CaptureInfo {
                target_id: None,
                process_id: None,
                source: "cdp".into(),
                system_recording_indicator: false,
                coordinate_space: "viewport".into(),
                notice: None,
            }),
            path: req.dest.clone(),
            scale,
            window: Some(window),
            window_id: None,
            region,
            annotated: None,
        })
    }

    async fn diagnose_shot_timeout(&self, page: &Page, error: Error, cdp_stage: &str) -> Error {
        let budget = std::time::Duration::from_millis(500);
        let (ready_state, visibility_state, url) = run_timeout_probes(
            budget,
            async {
                call(
                    page,
                    budget,
                    "Runtime.evaluate",
                    json!({"expression": "document.readyState", "returnByValue": true}),
                )
                .await
                .ok()
                .and_then(|v| v["result"]["value"].as_str().map(str::to_owned))
            },
            async {
                call(
                    page,
                    budget,
                    "Runtime.evaluate",
                    json!({"expression": "document.visibilityState", "returnByValue": true}),
                )
                .await
                .ok()
                .and_then(|v| v["result"]["value"].as_str().map(str::to_owned))
            },
            async { page.url().await.ok().flatten() },
        )
        .await;
        enrich_shot_timeout_error(
            error,
            ready_state,
            visibility_state,
            url.as_deref(),
            self.config.mode,
            cdp_stage,
        )
    }
}

/// Active CDP sub-stage of [`WebAdapter::screenshot`], stored in an atomic so
/// an outer deadline timeout preserves the exact stalled internal stage instead
/// of overwriting it with a generic label.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShotStage {
    ReadyTab = 0,
    ElementResolve = 1,
    LayoutMetrics = 2,
    CaptureScreenshot = 3,
    ViewportMetrics = 4,
    DevicePixelRatio = 5,
}

impl ShotStage {
    fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::ReadyTab,
            1 => Self::ElementResolve,
            2 => Self::LayoutMetrics,
            3 => Self::CaptureScreenshot,
            4 => Self::ViewportMetrics,
            5 => Self::DevicePixelRatio,
            _ => Self::CaptureScreenshot,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::ReadyTab => "ready_tab",
            Self::ElementResolve => "element_resolve",
            Self::LayoutMetrics => "layout_metrics",
            Self::CaptureScreenshot => "capture_screenshot",
            Self::ViewportMetrics => "viewport_metrics",
            Self::DevicePixelRatio => "device_pixel_ratio",
        }
    }
}

async fn run_with_stage_timeout<T>(
    limit: std::time::Duration,
    what: &str,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(limit, work).await {
        Ok(result) => result,
        Err(_) => Err(cdp::timeout(what, limit)),
    }
}

/// Runs the three screenshot timeout diagnostic probes concurrently under a
/// single shared time budget so total diagnostic overhead never exceeds
/// `budget` even when all probes hang.
async fn run_timeout_probes<F1, F2, F3>(
    budget: std::time::Duration,
    ready: F1,
    visibility: F2,
    url: F3,
) -> (Option<String>, Option<String>, Option<String>)
where
    F1: std::future::Future<Output = Option<String>>,
    F2: std::future::Future<Output = Option<String>>,
    F3: std::future::Future<Output = Option<String>>,
{
    let (r, v, u) = tokio::join!(
        tokio::time::timeout(budget, ready),
        tokio::time::timeout(budget, visibility),
        tokio::time::timeout(budget, url),
    );
    (r.ok().flatten(), v.ok().flatten(), u.ok().flatten())
}

fn shot_capture_params(clip: Option<Value>) -> Value {
    let mut params = json!({
        "format": "png",
        "fromSurface": true,
        "captureBeyondViewport": false,
    });
    if let Some(clip) = clip {
        params["clip"] = clip;
    }
    params
}

fn enrich_shot_timeout_error(
    mut error: Error,
    ready_state: Option<String>,
    visibility_state: Option<String>,
    url: Option<&str>,
    mode: Mode,
    cdp_stage: &str,
) -> Error {
    if !error.details.is_object() {
        error.details = json!({"adapter_details": error.details});
    }
    let mode_name = match mode {
        Mode::Launch => "launch",
        Mode::Connect => "connect",
    };
    error.details["ready_state"] = json!(ready_state);
    error.details["visibility_state"] = json!(visibility_state);
    error.details["url"] = json!(url.map(tabs::shown_url));
    error.details["mode"] = json!(mode_name);
    error.details["cdp_stage"] = json!(cdp_stage);
    error
}

/// The generation the ref table was built for; screenshots carry only the element.
fn live_generation(live: &Live, element: u32) -> Result<u64> {
    live.refs
        .generation()
        .ok_or_else(|| refs::stale(format!("e{element}: no successful web snapshot yet")))
}

fn viewport_bounds(viewport: &Value) -> Bounds {
    let number = |key: &str| viewport[key].as_f64().unwrap_or(0.0);
    Bounds {
        x: number("pageX"),
        y: number("pageY"),
        w: number("clientWidth"),
        h: number("clientHeight"),
    }
}

fn remote_text(object: &RemoteObject) -> String {
    if let Some(value) = &object.value {
        return match value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
    }
    if let Some(value) = &object.unserializable_value {
        return serde_json::to_value(value)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
    }
    object.description.clone().unwrap_or_default()
}

fn log_url(url: Option<&str>, redact: bool) -> Option<String> {
    url.map(|url| {
        if redact {
            tabs::shown_url(url)
        } else {
            url.to_owned()
        }
    })
}

/// Whether an action needs the selected tab drawn: input events reach a
/// hidden tab's page late or not at all. An action that brings the tab
/// forward itself (allowed foreground) is not refused for it.
fn act_needs_visible_tab(
    declared: Option<&ActionCapability>,
    input: InputMode,
    policy: FocusPolicy,
) -> bool {
    let Some(declared) = declared else {
        return false;
    };
    let targeted = declared.input_class == InputClass::TargetedInput
        || (input == InputMode::Human && declared.human.is_some());
    targeted && !(declared.needs_foreground && policy == FocusPolicy::AllowForeground)
}

fn decode_base64(data: &str) -> Result<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| Error::adapter_failed(format!("the screenshot data is not base64: {e}")))
}

/// `press`, `toggle` and `focus` have a `human` route (pointer events to
/// the tab) in a launched browser. In `connect` mode pointer input needs
/// the owner's tab in the foreground, so they stay DOM calls there.
pub fn capabilities(mode: Mode, input: InputMode) -> Capabilities {
    let semantic = ActionCapability {
        support: Support::Supported,
        input_class: InputClass::Semantic,
        needs_foreground: false,
        point: false,
        human: None,
    };
    let targeted = ActionCapability {
        support: Support::Supported,
        input_class: InputClass::TargetedInput,
        needs_foreground: mode == Mode::Connect,
        point: false,
        human: None,
    };
    let mut actions = BTreeMap::new();
    for op in [
        ActionOp::Press,
        ActionOp::SetValue,
        ActionOp::Focus,
        ActionOp::Toggle,
        ActionOp::Select,
        ActionOp::ScrollIntoView,
    ] {
        actions.insert(op, semantic);
    }
    if mode == Mode::Launch {
        for op in [ActionOp::Press, ActionOp::Toggle, ActionOp::Focus] {
            actions.insert(
                op,
                ActionCapability {
                    human: Some(InputClass::TargetedInput),
                    ..semantic
                },
            );
        }
    }
    for op in [ActionOp::TypeText, ActionOp::Key, ActionOp::ReplaceText] {
        actions.insert(op, targeted);
    }
    actions.insert(ActionOp::SelectText, semantic);
    for op in ActionOp::ALL.into_iter().filter(|op| op.takes_point()) {
        actions.insert(
            op,
            ActionCapability {
                point: true,
                ..targeted
            },
        );
    }
    Capabilities {
        snapshot: Support::Supported,
        screenshot: Support::Supported,
        actions,
        permission_details: BTreeMap::new(),
        unsupported_details: BTreeMap::new(),
        partial_details: BTreeMap::new(),
        default_input: input,
        batch: Support::Supported,
    }
}

/// Refuses a batch, before its first input, when a `key` entry names a key
/// or modifier the browser cannot press.
fn check_batch_keys(req: &ActBatchRequest) -> Result<()> {
    for (index, item) in req.items.iter().enumerate() {
        if let qracer_core::batch::BatchItem::Act {
            op: ActionOp::Key,
            value,
            ..
        } = item
        {
            script::key_chord(value.as_deref().unwrap_or_default()).map_err(|mut error| {
                if !error.details.is_object() {
                    error.details = json!({});
                }
                error.details["index"] = json!(index);
                error.before_dispatch()
            })?;
        }
    }
    Ok(())
}

/// Sends a batch's entries one after another through [`Adapter::act`], with
/// only the requested pauses between them.
struct WebDelivery<'a> {
    adapter: &'a WebAdapter,
}

#[async_trait]
impl Deliver for WebDelivery<'_> {
    async fn deliver(&mut self, delivery: Delivery) -> Result<Option<ActOutcome>> {
        match delivery {
            Delivery::Act(req) => self.adapter.act(*req).await.map(Some),
            Delivery::Wait(pause) => {
                tokio::time::sleep(pause).await;
                Ok(None)
            }
        }
    }
}

#[async_trait]
impl Adapter for WebAdapter {
    fn identity_pattern(&self, value: &Value) -> qracer_core::adapter::IdentityPattern {
        use qracer_core::adapter::IdentityPattern;
        let canonical = config::target_spec(value).ok().map(|target| {
            IdentityPattern::Fields(
                [
                    (
                        "url".into(),
                        IdentityPattern::PrefixOf(target.url().to_owned()),
                    ),
                    (
                        "attach".into(),
                        IdentityPattern::PrefixOf(target.url().to_owned()),
                    ),
                ]
                .into(),
            )
        });
        IdentityPattern::Any(vec![
            IdentityPattern::from_target(value),
            canonical.unwrap_or_else(|| IdentityPattern::from_target(value)),
        ])
    }

    fn describe(&self) -> AdapterInfo {
        AdapterInfo {
            prepare_options: Default::default(),
            name: self.name.clone(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            protocol: ADAPTER_PROTOCOL_VERSION,
            capabilities: self.capabilities(),
        }
    }

    async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome> {
        let target = config::target_spec(&req.target)?;
        if matches!(target, WebTarget::Attach(_)) && self.config.mode != Mode::Connect {
            return Err(Error::invalid_args(
                "attach uses a page of a running browser; it needs the adapter in mode \"connect\" (--connect URL)",
            ));
        }
        let mut slot = self.live.lock().await;
        if slot.is_some() {
            return Err(Error::adapter_failed(
                "this web adapter session is already prepared",
            ));
        }
        let (live, identity) = self.open(&target).await?;
        let mut state = json!({
            "mode": match self.config.mode { Mode::Launch => "launch", Mode::Connect => "connect" },
            "tab": live.target_id,
            "attached": live.attached,
        });
        let mut owned = Vec::new();
        if let Some(launched) = &live.launched {
            state["browser_pid"] = json!(launched.pid);
            state["profile"] = json!(launched.profile_dir());
            state["headless"] = json!(self.config.headless);
            if let Some(pid) = launched.pid {
                owned.push(OwnedProcess {
                    pid,
                    // A process group on Unix; on Windows the job object
                    // ends Chrome when the daemon's handle closes.
                    group: cfg!(unix),
                    temp_dirs: launched.profile_dir().into_iter().collect(),
                });
            }
        }
        *slot = Some(live);
        Ok(PrepareOutcome {
            target: identity,
            state,
            owned,
            profile: None,
        })
    }

    async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot> {
        let _interactive = self.capture_gate.enter(false);
        let mut slot = self.live.lock().await;
        let live = slot.as_mut().ok_or_else(not_prepared)?;
        if let Err(error) = self.ready_tab(live, false).await {
            live.refs.invalidate();
            return Err(error);
        }
        let result =
            match tokio::time::timeout(self.config.timeout(), self.take_snapshot(live, &req)).await
            {
                Ok(result) => result,
                Err(_) => Err(cdp::timeout("the snapshot", self.config.timeout())),
            };
        if result.is_err() {
            live.refs.invalidate();
        }
        result
    }

    async fn act(&self, req: ActRequest) -> Result<ActOutcome> {
        let _interactive = self.capture_gate.enter(true);
        let mut slot = self.live.lock().await;
        let live = slot.as_mut().ok_or_else(not_prepared)?;
        let visible = act_needs_visible_tab(
            self.capabilities().actions.get(&req.op),
            req.input,
            req.focus_policy,
        );
        self.ready_tab(live, visible).await.map_err(|mut error| {
            error.details["action_dispatched"] = json!(false);
            error
        })?;
        self.release_keys(live).await.map_err(|mut error| {
            error.details["reason"] = json!("key_release_pending");
            error.details["action_dispatched"] = json!(false);
            error.details["pending_key_releases"] = json!(live.pending_key_releases);
            error
        })?;
        let what = format!("the {} action", req.op.as_str());
        let result = self.limited(&what, self.act_on(live, &req)).await;
        let mut result = match result {
            Err(mut error) if !live.pending_key_releases.is_empty() => {
                let recovery = self.release_keys(live).await;
                error.details["action_dispatched"] = json!(true);
                error.details["key_recovery"] = json!({
                    "released": live.pending_key_releases.is_empty(),
                    "pending": live.pending_key_releases,
                    "error": recovery.err(),
                });
                Err(error)
            }
            other => other,
        };
        // A click may have opened a popup or closed the selected tab; the
        // session stays on its tab either way.
        self.report_tab_changes(live, &mut result).await;
        result
    }

    async fn act_batch(&self, req: ActBatchRequest) -> Result<ActBatchOutcome> {
        check_batch_keys(&req)?;
        run_sequence(&req, &mut WebDelivery { adapter: self }).await
    }

    async fn recording_source(
        &self,
        fps: u32,
        _allow_system_capture: bool,
    ) -> Result<Arc<dyn qracer_core::adapter::RecordingSource>> {
        if self.config.mode == Mode::Connect {
            return Err(Error::new(
                ErrorCode::Unsupported,
                "recording requires a locally launched browser with isolated capture requests",
            )
            .with_details(json!({"reason":"recording_connect_unsupported"})));
        }
        let slot = self.live.lock().await;
        let live = slot.as_ref().ok_or_else(not_prepared)?;
        let page = live.page.clone();
        let latest = Arc::new(Mutex::new(None));
        let received = latest.clone();
        let gate = Arc::clone(&self.capture_gate);
        gate.set_protected(false);
        let loop_gate = Arc::clone(&gate);
        let target_period = std::time::Duration::from_secs_f64(1.0 / f64::from(fps.clamp(1, 30)));
        let task = tokio::spawn(async move {
            let mut sequence = 0;
            let mut seen_resume_epoch = loop_gate.snapshot().resume_epoch;
            let mut last_valid_received_at = None;
            let mut last_capture_finished_at = None;
            let mut last_capture_duration = std::time::Duration::ZERO;
            let mut last_attempt_failed = false;
            loop {
                loop {
                    let notified = loop_gate.changed.notified();
                    let state = loop_gate.snapshot();
                    if state.resume_epoch != seen_resume_epoch {
                        seen_resume_epoch = state.resume_epoch;
                        last_valid_received_at = None;
                        last_capture_finished_at = None;
                        last_attempt_failed = false;
                    }
                    match capture_wait_decision(
                        std::time::Instant::now(),
                        target_period,
                        state,
                        last_valid_received_at,
                        last_capture_finished_at,
                        last_capture_duration,
                        last_attempt_failed,
                    ) {
                        CaptureWait::Now => break,
                        CaptureWait::Protected => {
                            notified.await;
                        }
                        CaptureWait::Sleep(duration) => {
                            let _ = tokio::time::timeout(duration, notified).await;
                        }
                    }
                }
                loop_gate.clear_post_act();
                let started = std::time::Instant::now();
                let captured = capture_recording_frame(|method, params| {
                    call(&page, std::time::Duration::from_secs(2), method, params)
                })
                .await
                .map(|mut frame| {
                    sequence += 1;
                    frame.sequence = sequence;
                    frame
                });
                let finished = std::time::Instant::now();
                last_capture_finished_at = Some(finished);
                last_capture_duration = finished.saturating_duration_since(started);
                match &captured {
                    Ok(frame) => {
                        last_valid_received_at = Some(frame.received_at);
                        last_attempt_failed = false;
                    }
                    Err(_) => {
                        last_attempt_failed = true;
                    }
                }
                keep_unless_protected(&received, &loop_gate, captured);
            }
        });
        Ok(Arc::new(WebRecording {
            latest,
            gate,
            last_returned_sequence: std::sync::atomic::AtomicU64::new(0),
            task,
            closed: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    async fn screenshot(&self, req: ShotRequest) -> Result<Shot> {
        let _interactive = self.capture_gate.enter(false);
        let mut slot = self.live.lock().await;
        let live = slot.as_mut().ok_or_else(not_prepared)?;
        let page = live.page.clone();
        let stage = std::sync::atomic::AtomicU8::new(ShotStage::ReadyTab as u8);
        if let Err(error) = self.ready_tab(live, true).await {
            return Err(if error.code == ErrorCode::Timeout {
                self.diagnose_shot_timeout(&page, error, ShotStage::ReadyTab.as_str())
                    .await
            } else {
                error
            });
        }
        match run_with_stage_timeout(
            self.config.timeout(),
            "the screenshot",
            self.shoot(live, &req, &stage),
        )
        .await
        {
            Ok(shot) => Ok(shot),
            Err(error) if error.code == ErrorCode::Timeout => {
                let stalled =
                    ShotStage::from_u8(stage.load(std::sync::atomic::Ordering::Relaxed)).as_str();
                Err(self.diagnose_shot_timeout(&page, error, stalled).await)
            }
            Err(error) => Err(error),
        }
    }

    async fn window(&self, _req: WindowRequest) -> Result<Option<Bounds>> {
        let _interactive = self.capture_gate.enter(false);
        let mut slot = self.live.lock().await;
        let live = slot.as_mut().ok_or_else(not_prepared)?;
        // Before a point action reads the page size: a closed tab is refused
        // here, a hidden one by the action itself.
        self.ready_tab(live, false).await?;
        let page = live.page.clone();
        self.limited("reading the viewport", self.viewport(&page))
            .await
            .map(Some)
    }

    async fn cleanup(&self, _req: CleanupRequest) -> Result<CleanupOutcome> {
        let live = self.live.lock().await.take();
        let released = match live {
            Some(live) => self.close(live).await,
            None => Vec::new(),
        };
        Ok(CleanupOutcome {
            released,
            restored: Vec::new(),
        })
    }

    fn take_diagnostics(&self) -> Option<Value> {
        self.logs.lock().expect("log lock").take()
    }

    async fn tabs(&self, req: TabRequest) -> Result<TabReport> {
        let _interactive = self.capture_gate.enter(false);
        let mut slot = self.live.lock().await;
        let live = slot.as_mut().ok_or_else(not_prepared)?;
        self.limited("listing the tabs", self.tab_report(live, &req))
            .await
    }

    async fn native_process(&self) -> Result<u32> {
        let mut slot = self.live.lock().await;
        let live = slot.as_mut().ok_or_else(not_prepared)?;
        self.launched_window_process(live)
    }
}

async fn dispatch_key_events<F, Fut>(
    pending: &mut Vec<Value>,
    presses: Vec<(Value, Value)>,
    mut send: F,
) -> Result<()>
where
    F: FnMut(Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    for (down, up) in presses {
        pending.push(up);
        send(down).await?;
    }
    release_key_events(pending, send).await
}

async fn release_key_events<F, Fut>(pending: &mut Vec<Value>, mut send: F) -> Result<()>
where
    F: FnMut(Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let mut failure = None;
    for index in (0..pending.len()).rev() {
        let mut up = pending[index].clone();
        let modifiers = pending
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index)
            .fold(0, |bits, (_, event)| {
                bits | script::modifier_bit(event["key"].as_str().unwrap_or_default())
            });
        up["modifiers"] = json!(modifiers);
        match send(up).await {
            Ok(_) => {
                pending.remove(index);
            }
            Err(error) => {
                if failure.is_none() {
                    failure = Some(error);
                }
            }
        }
    }
    failure.map_or(Ok(()), Err)
}

fn reported_input_path(declared: InputClass, op: ActionOp, requested: InputMode) -> InputMode {
    if declared == InputClass::Semantic
        || (op == ActionOp::TypeText && requested == InputMode::Semantic)
    {
        InputMode::Semantic
    } else {
        InputMode::Human
    }
}

fn not_prepared() -> Error {
    Error::new(
        ErrorCode::SessionNotFound,
        "the web adapter has no open page (it was cleaned up or never prepared)",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch_with_bad_key_at(index: usize) -> ActBatchRequest {
        let click = qracer_core::batch::BatchItem::Act {
            target: ActTarget::Element { element: 2 },
            op: ActionOp::Click,
            value: None,
            scroll: None,
            input: InputMode::Human,
        };
        let mut items = vec![
            click.clone(),
            qracer_core::batch::BatchItem::Wait { ms: 50 },
            click,
        ];
        items.insert(
            index,
            qracer_core::batch::BatchItem::Act {
                target: ActTarget::Element { element: 4 },
                op: ActionOp::Key,
                value: Some("Hyper+a".into()),
                scroll: None,
                input: InputMode::Human,
            },
        );
        ActBatchRequest {
            session: qracer_core::adapter::SessionContext {
                id: qracer_core::session::SessionId::parse("S1").unwrap(),
                feature_id: None,
                scene_id: None,
            },
            state: Value::Null,
            generation: 1,
            items,
            focus_policy: FocusPolicy::Strict,
            fallback: true,
        }
    }

    /// Harm if it fails: a key the browser cannot press is found only when
    /// its turn comes, after the clicks before it were sent.
    #[tokio::test]
    async fn a_batch_with_a_bad_key_anywhere_is_refused_before_any_input() {
        let adapter = WebAdapter::new("web", json!({})).unwrap();
        for index in [0, 2] {
            let error = adapter
                .act_batch(batch_with_bad_key_at(index))
                .await
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidArgs, "{error:?}");
            assert_eq!(error.details["index"], index);
            assert_eq!(error.details["action_dispatched"], false);
            assert_eq!(error.details["phase"], "pre_action_validation");
        }
    }

    #[tokio::test]
    async fn recording_capture_keeps_request_time_when_delivery_crosses_a_privacy_boundary() {
        let boundary = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let frame = capture_recording_frame(|method, params| {
            let boundary = boundary.clone();
            let calls = calls.clone();
            async move {
                calls.lock().unwrap().push((method, params));
                if method == "Page.captureScreenshot" {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    boundary.store(qracer_core::adapter::monotonic_ms(), std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    Ok(json!({"data":"iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAC0lEQVR4nGNgQAYAAA4AAamRc7EAAAAASUVORK5CYII="}))
                } else {
                    Ok(json!({"cssLayoutViewport":{"pageX":40,"pageY":80,"clientWidth":1920,"clientHeight":1080}}))
                }
            }
        }).await.unwrap();
        let boundary = boundary.load(std::sync::atomic::Ordering::SeqCst);
        assert!(frame.captured_mono_ms.unwrap() < boundary);
        assert!(frame.received_mono_ms >= boundary);
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.iter().map(|(method, _)| *method).collect::<Vec<_>>(),
            [
                "Page.getLayoutMetrics",
                "Page.captureScreenshot",
                "Page.getLayoutMetrics"
            ]
        );
        assert_eq!(calls[1].1["clip"]["x"].as_f64(), Some(40.0));
        assert_eq!(calls[1].1["captureBeyondViewport"], false);
        assert_eq!(calls[1].1["fromSurface"], true);
        assert_eq!(frame.geometry.unwrap().x, 0.0);
        assert!((calls[1].1["clip"]["scale"].as_f64().unwrap() - 2.0 / 3.0).abs() < 1e-12);
    }

    #[tokio::test]
    async fn recording_capture_rejects_a_viewport_changed_during_capture() {
        let mut reads = 0;
        let result = capture_recording_frame(|method, _| {
            let reply = if method == "Page.captureScreenshot" {
                json!({"data":"iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAC0lEQVR4nGNgQAYAAA4AAamRc7EAAAAASUVORK5CYII="})
            } else {
                reads += 1;
                json!({"cssLayoutViewport":{"pageX":reads,"pageY":0,"clientWidth":100,"clientHeight":100}})
            };
            std::future::ready(Ok(reply))
        }).await;
        assert_eq!(
            result.err().unwrap().details["reason"],
            "recording_viewport_changed"
        );
    }

    #[test]
    fn shot_capture_params_and_timeout_diagnostics_preserve_surface_and_stage() {
        let full = shot_capture_params(None);
        assert_eq!(full["format"], "png");
        assert_eq!(full["fromSurface"], true);
        assert_eq!(full["captureBeyondViewport"], false);
        assert!(full.get("clip").is_none());

        let clipped = shot_capture_params(Some(
            json!({"x": 1.0, "y": 2.0, "width": 30.0, "height": 40.0, "scale": 1}),
        ));
        assert_eq!(clipped["fromSurface"], true);
        assert_eq!(clipped["captureBeyondViewport"], false);
        assert_eq!(clipped["clip"]["width"], 30.0);

        let base = cdp::timeout("Page.captureScreenshot", std::time::Duration::from_secs(30));
        let enriched = enrich_shot_timeout_error(
            base,
            Some("interactive".into()),
            Some("hidden".into()),
            Some("https://user:pass@example.com/app?token=SECRET#frag"),
            Mode::Launch,
            "capture_screenshot",
        );
        assert_eq!(enriched.code, ErrorCode::Timeout);
        assert_eq!(enriched.details["ready_state"], "interactive");
        assert_eq!(enriched.details["visibility_state"], "hidden");
        assert_eq!(enriched.details["url"], "https://example.com/app?…");
        assert_eq!(enriched.details["mode"], "launch");
        assert_eq!(enriched.details["cdp_stage"], "capture_screenshot");
        assert!(!serde_json::to_string(&enriched).unwrap().contains("SECRET"));
    }

    #[tokio::test]
    async fn outer_screenshot_timeout_preserves_inner_stage_and_diagnostic_probes_share_single_budget()
     {
        // 1. Outer timeout preserves inner stage (never overwritten to "screenshot_total").
        let stage =
            std::sync::Arc::new(std::sync::atomic::AtomicU8::new(ShotStage::ReadyTab as u8));
        let stage_inner = std::sync::Arc::clone(&stage);
        let result: Result<()> = run_with_stage_timeout(
            std::time::Duration::from_millis(25),
            "the screenshot",
            async move {
                stage_inner.store(
                    ShotStage::CaptureScreenshot as u8,
                    std::sync::atomic::Ordering::Relaxed,
                );
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                Ok(())
            },
        )
        .await;
        let err = result.unwrap_err();
        assert_eq!(err.code, ErrorCode::Timeout);
        assert_eq!(
            ShotStage::from_u8(stage.load(std::sync::atomic::Ordering::Relaxed)).as_str(),
            "capture_screenshot"
        );

        // 2. Three hanging diagnostic probes share one total budget (50ms), not 3x50ms.
        let started = std::time::Instant::now();
        let (ready, vis, url) = run_timeout_probes(
            std::time::Duration::from_millis(60),
            async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                Some("complete".to_owned())
            },
            async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                Some("visible".to_owned())
            },
            async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                Some("https://example.com".to_owned())
            },
        )
        .await;
        let elapsed = started.elapsed();
        assert!(ready.is_none() && vis.is_none() && url.is_none());
        assert!(
            elapsed < std::time::Duration::from_millis(140),
            "three probes exceeded single budget: {elapsed:?}"
        );

        // 3. Fast probes return values while one hanging probe times out within the same single budget.
        let (ready, vis, url) = run_timeout_probes(
            std::time::Duration::from_millis(60),
            async { Some("complete".to_owned()) },
            async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                Some("visible".to_owned())
            },
            async { Some("https://example.com/ok".to_owned()) },
        )
        .await;
        assert_eq!(ready.as_deref(), Some("complete"));
        assert!(vis.is_none());
        assert_eq!(url.as_deref(), Some("https://example.com/ok"));
    }

    #[tokio::test]
    async fn keyboard_failures_release_attempted_keys_without_replaying_input() {
        for fail_at in 0..6 {
            let mut pending = Vec::new();
            let mut sent = Vec::new();
            let mut position = 0;
            let error = dispatch_key_events(
                &mut pending,
                script::key_chord("Ctrl+Shift+k").unwrap(),
                |event| {
                    sent.push(event);
                    let fail = position == fail_at;
                    position += 1;
                    std::future::ready(if fail {
                        Err(Error::adapter_failed("injected transport failure"))
                    } else {
                        Ok(json!({}))
                    })
                },
            )
            .await
            .unwrap_err();
            assert!(error.message.contains("injected"));
            assert!(!pending.is_empty(), "failure at {fail_at}");
            let mut recovered = Vec::new();
            release_key_events(&mut pending, |event| {
                recovered.push(event);
                std::future::ready(Ok(json!({})))
            })
            .await
            .unwrap();
            assert!(pending.is_empty());
            assert!(recovered.iter().all(|event| event["type"] == "keyUp"));
            assert_eq!(recovered.last().unwrap()["modifiers"], 0);
            assert_eq!(
                sent.iter().filter(|event| event["type"] != "keyUp").count(),
                (fail_at + 1).min(3)
            );
        }
    }

    #[tokio::test]
    async fn keyboard_release_continues_after_failure_and_retries_only_pending_keys() {
        let mut pending: Vec<Value> = script::key_chord("Ctrl+Shift+k")
            .unwrap()
            .into_iter()
            .map(|(_, up)| up)
            .collect();
        let mut sent = Vec::new();
        release_key_events(&mut pending, |event| {
            let fail = event["key"] == "Shift";
            sent.push(event);
            std::future::ready(if fail {
                Err(Error::adapter_failed("release failed"))
            } else {
                Ok(json!({}))
            })
        })
        .await
        .unwrap_err();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0]["modifiers"], 10);
        assert_eq!(sent[1]["modifiers"], 2);
        assert_eq!(sent[2]["modifiers"], 8);
        assert_eq!(pending.len(), 1);
        release_key_events(&mut pending, |event| {
            assert_eq!(event["key"], "Shift");
            assert_eq!(event["modifiers"], 0);
            std::future::ready(Ok(json!({})))
        })
        .await
        .unwrap();
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn cancelled_keyboard_dispatch_retains_release_for_recovery() {
        let mut pending = Vec::new();
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(10),
            dispatch_key_events(
                &mut pending,
                script::key_chord("Shift+Tab").unwrap(),
                |_| std::future::pending::<Result<Value>>(),
            ),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(pending.len(), 1);
        release_key_events(&mut pending, |event| {
            assert_eq!(event["key"], "Shift");
            assert_eq!(event["modifiers"], 0);
            std::future::ready(Ok(json!({})))
        })
        .await
        .unwrap();
        assert!(pending.is_empty());
    }

    #[test]
    fn element_actions_get_a_human_route_only_in_a_launched_browser() {
        let launched = capabilities(Mode::Launch, InputMode::Human);
        assert_eq!(launched.default_input, InputMode::Human);
        for op in [ActionOp::Press, ActionOp::Toggle, ActionOp::Focus] {
            assert_eq!(
                launched.actions[&op].human,
                Some(InputClass::TargetedInput),
                "{op:?}"
            );
        }
        assert_eq!(launched.actions[&ActionOp::SetValue].human, None);
        let connected = capabilities(Mode::Connect, InputMode::Human);
        assert!(connected.actions.values().all(|c| c.human.is_none()));
    }

    /// Harm if it fails: pointer or key input is sent to a hidden tab of a
    /// browser with windows, where Chrome delivers it late or not at all, or
    /// an allowed foreground action is refused although it shows the tab
    /// itself.
    #[test]
    fn input_actions_need_a_drawn_tab_unless_they_bring_it_forward() {
        let launched = capabilities(Mode::Launch, InputMode::Human);
        let connected = capabilities(Mode::Connect, InputMode::Human);
        let strict = FocusPolicy::from_allow_foreground(false);
        let allowed = FocusPolicy::AllowForeground;
        let needs = |caps: &Capabilities, op, input, policy| {
            act_needs_visible_tab(caps.actions.get(&op), input, policy)
        };
        for op in [
            ActionOp::Click,
            ActionOp::TypeText,
            ActionOp::Key,
            ActionOp::Scroll,
        ] {
            assert!(needs(&launched, op, InputMode::Human, strict), "{op:?}");
            assert!(needs(&launched, op, InputMode::Human, allowed), "{op:?}");
            assert!(needs(&connected, op, InputMode::Human, strict), "{op:?}");
            assert!(!needs(&connected, op, InputMode::Human, allowed), "{op:?}");
        }
        assert!(needs(&launched, ActionOp::Press, InputMode::Human, strict));
        assert!(!needs(
            &launched,
            ActionOp::Press,
            InputMode::Semantic,
            strict
        ));
        assert!(!needs(
            &launched,
            ActionOp::SetValue,
            InputMode::Human,
            strict
        ));
        assert!(!needs(
            &connected,
            ActionOp::Press,
            InputMode::Human,
            strict
        ));
        assert!(!act_needs_visible_tab(None, InputMode::Human, strict));
    }

    /// Harm if it fails: a sign-in token in a popup's URL reaches the
    /// evidence through its console log.
    #[test]
    fn popup_log_urls_are_shown_like_listed_urls() {
        let url = Some("https://id.example/cb?code=secret#x");
        assert_eq!(
            log_url(url, true).as_deref(),
            Some("https://id.example/cb?…")
        );
        assert_eq!(log_url(url, false).as_deref(), url);
        assert_eq!(log_url(None, true), None);
    }

    /// Harm if it fails: web type-text with --input semantic uses Input.insertText yet reports
    /// human input in evidence, misleading QA into counting bulk insertion as per-key typing.
    #[test]
    fn semantic_type_text_reports_semantic_input_path() {
        assert_eq!(
            reported_input_path(
                InputClass::TargetedInput,
                ActionOp::TypeText,
                InputMode::Semantic,
            ),
            InputMode::Semantic
        );
        assert_eq!(
            reported_input_path(
                InputClass::TargetedInput,
                ActionOp::TypeText,
                InputMode::Human,
            ),
            InputMode::Human
        );
        assert_eq!(
            reported_input_path(
                InputClass::TargetedInput,
                ActionOp::Key,
                InputMode::Semantic
            ),
            InputMode::Human
        );
        assert_eq!(
            reported_input_path(InputClass::Semantic, ActionOp::Press, InputMode::Semantic),
            InputMode::Semantic
        );
    }

    #[test]
    fn capture_pacing_yields_to_interactive_work_without_starving_freshness() {
        let base = std::time::Instant::now();
        let period = std::time::Duration::from_millis(33);
        let idle = CaptureGateSnapshot::default();
        assert_eq!(
            capture_wait_decision(
                base,
                period,
                idle,
                None,
                None,
                std::time::Duration::ZERO,
                false
            ),
            CaptureWait::Now
        );
        assert_eq!(
            capture_wait_decision(
                base,
                period,
                CaptureGateSnapshot {
                    protected: true,
                    ..idle
                },
                Some(base),
                Some(base),
                std::time::Duration::from_millis(48),
                false,
            ),
            CaptureWait::Protected
        );
        assert_eq!(
            capture_wait_decision(
                base + std::time::Duration::from_millis(5),
                period,
                idle,
                Some(base),
                Some(base),
                std::time::Duration::from_millis(48),
                false,
            ),
            CaptureWait::Sleep(std::time::Duration::from_millis(20))
        );
        assert_eq!(
            capture_wait_decision(
                base + std::time::Duration::from_millis(100),
                period,
                CaptureGateSnapshot { active: 1, ..idle },
                Some(base),
                Some(base),
                std::time::Duration::from_millis(48),
                false,
            ),
            CaptureWait::Sleep(CAPTURE_MAX_ACTIVE_WAIT)
        );
        assert_eq!(
            capture_wait_decision(
                base + CAPTURE_FRESHNESS_CEILING,
                period,
                CaptureGateSnapshot { active: 1, ..idle },
                Some(base),
                Some(base),
                std::time::Duration::from_millis(48),
                false,
            ),
            CaptureWait::Now
        );
        assert_eq!(
            capture_wait_decision(
                base + CAPTURE_FRESHNESS_CEILING + std::time::Duration::from_millis(1),
                period,
                CaptureGateSnapshot { active: 1, ..idle },
                Some(base),
                Some(base + CAPTURE_FRESHNESS_CEILING),
                std::time::Duration::from_millis(1),
                true,
            ),
            CaptureWait::Sleep(std::time::Duration::from_millis(32))
        );
        assert_eq!(
            capture_wait_decision(
                base + std::time::Duration::from_millis(240),
                period,
                CaptureGateSnapshot {
                    last_interactive_at: Some(base + std::time::Duration::from_millis(220)),
                    ..idle
                },
                Some(base),
                Some(base),
                std::time::Duration::from_millis(48),
                false,
            ),
            CaptureWait::Sleep(std::time::Duration::from_millis(45))
        );
        assert_eq!(
            capture_wait_decision(
                base + std::time::Duration::from_millis(230),
                period,
                CaptureGateSnapshot {
                    last_interactive_at: Some(base + std::time::Duration::from_millis(229)),
                    last_act_finished_at: Some(base + std::time::Duration::from_millis(229)),
                    ready_after_act: true,
                    last_was_act: true,
                    ..idle
                },
                Some(base),
                Some(base),
                std::time::Duration::from_millis(48),
                false,
            ),
            CaptureWait::Sleep(std::time::Duration::from_millis(5))
        );
        assert_eq!(
            capture_wait_decision(
                base + std::time::Duration::from_millis(260),
                period,
                CaptureGateSnapshot {
                    last_interactive_at: Some(base + std::time::Duration::from_millis(260)),
                    last_act_finished_at: Some(base + std::time::Duration::from_millis(230)),
                    ready_after_act: true,
                    last_was_act: false,
                    ..idle
                },
                Some(base),
                Some(base),
                std::time::Duration::from_millis(48),
                false,
            ),
            CaptureWait::Now
        );
    }

    #[tokio::test]
    async fn recording_capture_omits_clip_when_viewport_fits_within_limit() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let frame = capture_recording_frame(|method, params| {
            let calls = calls.clone();
            async move {
                calls.lock().unwrap().push((method, params));
                if method == "Page.captureScreenshot" {
                    Ok(json!({"data":"iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAC0lEQVR4nGNgQAYAAA4AAamRc7EAAAAASUVORK5CYII="}))
                } else {
                    Ok(json!({"cssLayoutViewport":{"pageX":12,"pageY":24,"clientWidth":1265,"clientHeight":713}}))
                }
            }
        })
        .await
        .unwrap();
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.iter().map(|(method, _)| *method).collect::<Vec<_>>(),
            [
                "Page.getLayoutMetrics",
                "Page.captureScreenshot",
                "Page.getLayoutMetrics"
            ]
        );
        assert!(calls[1].1.get("clip").is_none());
        assert_eq!(calls[1].1["captureBeyondViewport"], false);
        assert_eq!(calls[1].1["fromSurface"], true);
        assert_eq!(frame.geometry.unwrap().w, 1265.0);
        assert_eq!(frame.geometry.unwrap().h, 713.0);
    }

    /// Harm if it fails: a capture that finished while the protection was
    /// being turned on is stored after the frame was dropped, and that
    /// frame of the protected page stays in memory for the whole interval.
    #[test]
    fn a_capture_racing_the_protection_is_never_kept_once_it_is_on() {
        let frame = || {
            Ok(WebRecordingFrame {
                png: Arc::new(vec![7]),
                sequence: 1,
                received_at: std::time::Instant::now(),
                geometry: None,
                received_mono_ms: 1,
                captured_mono_ms: Some(1),
            })
        };
        for _ in 0..200 {
            let latest: Arc<LatestFrame> = Arc::new(Mutex::new(None));
            let gate = Arc::new(CaptureGate::new());
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let capturing = {
                let (latest, gate, stop) = (latest.clone(), gate.clone(), stop.clone());
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                        keep_unless_protected(&latest, &gate, frame());
                    }
                    // One more capture finishing after the switch.
                    keep_unless_protected(&latest, &gate, frame());
                })
            };
            std::thread::yield_now();
            protect_latest(&latest, &gate, true);
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            capturing.join().unwrap();
            assert!(latest.lock().unwrap().is_none(), "a frame survived");
            protect_latest(&latest, &gate, false);
            keep_unless_protected(&latest, &gate, frame());
            assert!(latest.lock().unwrap().is_some(), "kept again after the end");
        }
    }

    /// Harm if it fails: the last page frame captured before a protection
    /// stays in memory for the whole protected interval.
    #[tokio::test]
    async fn protection_drops_the_last_captured_frame() {
        use qracer_core::adapter::RecordingSource as _;
        let recording = WebRecording {
            closed: std::sync::atomic::AtomicBool::new(false),
            latest: Arc::new(Mutex::new(Some(Ok(WebRecordingFrame {
                png: Arc::new(vec![1, 2, 3]),
                sequence: 1,
                received_at: std::time::Instant::now(),
                geometry: None,
                received_mono_ms: 1,
                captured_mono_ms: Some(1),
            })))),
            gate: Arc::new(CaptureGate::new()),
            last_returned_sequence: std::sync::atomic::AtomicU64::new(0),
            task: tokio::spawn(std::future::pending()),
        };
        assert!(recording.frame().await.is_ok(), "a fresh frame before");
        recording.set_protected(true);
        assert!(recording.latest.lock().unwrap().is_none());
        assert!(recording.gate.snapshot().protected);
        assert_eq!(
            recording.frame().await.err().map(|error| error.code),
            Some(ErrorCode::Timeout),
            "nothing to return until a capture after the protection"
        );
        recording.set_protected(false);
        assert!(!recording.gate.snapshot().protected);
    }

    #[test]
    fn capture_gate_tracks_inline_expect_and_protection_resume() {
        let gate = Arc::new(CaptureGate::new());
        {
            let _act = gate.enter(true);
            assert_eq!(gate.snapshot().active, 1);
            assert!(gate.snapshot().ready_after_act);
        }
        assert_eq!(gate.snapshot().active, 0);
        assert!(gate.snapshot().last_was_act);
        {
            let _expect_snapshot = gate.enter(false);
            assert!(gate.snapshot().ready_after_act);
        }
        assert!(!gate.snapshot().last_was_act);
        assert!(gate.snapshot().ready_after_act);
        gate.set_protected(true);
        assert!(gate.snapshot().protected);
        assert_eq!(gate.snapshot().resume_epoch, 0);
        gate.set_protected(false);
        assert!(!gate.snapshot().protected);
        assert_eq!(gate.snapshot().resume_epoch, 1);
        assert!(!gate.snapshot().ready_after_act);
    }
}

async fn capture_recording_frame<F, Fut>(mut send: F) -> Result<WebRecordingFrame>
where
    F: FnMut(&'static str, Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let metrics = send("Page.getLayoutMetrics", json!({})).await?;
    let viewport = &metrics["cssLayoutViewport"];
    let window = viewport_bounds(viewport);
    let x = viewport["pageX"].as_f64().unwrap_or(f64::NAN);
    let y = viewport["pageY"].as_f64().unwrap_or(f64::NAN);
    if ![x, y, window.w, window.h].iter().all(|v| v.is_finite())
        || window.w <= 0.0
        || window.h <= 0.0
    {
        return Err(Error::adapter_failed("recording viewport is unavailable")
            .with_details(json!({"reason":"recording_source_unknown"})));
    }
    let scale = (1280.0 / window.w.max(window.h)).min(1.0);
    let mut params = json!({
        "format":"png",
        "fromSurface":true,
        "captureBeyondViewport":false,
        "optimizeForSpeed":true,
    });
    if scale < 1.0 {
        params["clip"] = json!({"x":x,"y":y,"width":window.w,"height":window.h,"scale":scale});
    }
    let captured_mono_ms = qracer_core::adapter::monotonic_ms();
    let captured = send("Page.captureScreenshot", params).await?;
    let received_at = std::time::Instant::now();
    let received_mono_ms = qracer_core::adapter::monotonic_ms();
    let data = captured["data"].as_str().unwrap_or_default();
    if data.len() > 16 * 1024 * 1024 {
        return Err(Error::new(
            ErrorCode::OutputLimit,
            "recording frame is too large",
        ));
    }
    let png = decode_base64(data)?;
    png::dimensions(&png)?;
    let after = send("Page.getLayoutMetrics", json!({})).await?;
    if after["cssLayoutViewport"] != *viewport {
        return Err(Error::new(
            ErrorCode::Timeout,
            "viewport changed during recording capture",
        )
        .with_details(json!({"reason":"recording_viewport_changed"})));
    }
    Ok(WebRecordingFrame {
        png: Arc::new(png),
        sequence: 0,
        received_at,
        geometry: Some(Bounds {
            x: 0.0,
            y: 0.0,
            ..window
        }),
        received_mono_ms,
        captured_mono_ms: Some(captured_mono_ms),
    })
}

#[derive(Default, Clone, Copy)]
struct CaptureGateSnapshot {
    active: usize,
    protected: bool,
    resume_epoch: u64,
    last_interactive_at: Option<std::time::Instant>,
    last_act_finished_at: Option<std::time::Instant>,
    ready_after_act: bool,
    last_was_act: bool,
}

struct CaptureGate {
    state: Mutex<CaptureGateSnapshot>,
    changed: tokio::sync::Notify,
}

struct InteractiveGuard {
    gate: Arc<CaptureGate>,
    is_act: bool,
}

impl CaptureGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(CaptureGateSnapshot::default()),
            changed: tokio::sync::Notify::new(),
        }
    }

    fn enter(self: &Arc<Self>, is_act: bool) -> InteractiveGuard {
        let now = std::time::Instant::now();
        {
            let mut state = self.state.lock().unwrap();
            state.active += 1;
            if is_act {
                state.ready_after_act = true;
            } else {
                let inline_expect = state.last_act_finished_at.is_some_and(|at| {
                    now.saturating_duration_since(at) <= CAPTURE_INLINE_EXPECT_WINDOW
                });
                if !inline_expect {
                    state.ready_after_act = false;
                }
            }
        }
        self.changed.notify_one();
        InteractiveGuard {
            gate: Arc::clone(self),
            is_act,
        }
    }

    fn set_protected(&self, protected: bool) {
        {
            let mut state = self.state.lock().unwrap();
            let resuming = state.protected && !protected;
            state.protected = protected;
            if resuming {
                state.resume_epoch += 1;
                state.ready_after_act = false;
            }
        }
        self.changed.notify_one();
    }

    fn clear_post_act(&self) {
        self.state.lock().unwrap().ready_after_act = false;
    }

    fn snapshot(&self) -> CaptureGateSnapshot {
        *self.state.lock().unwrap()
    }
}

impl Drop for InteractiveGuard {
    fn drop(&mut self) {
        let now = std::time::Instant::now();
        {
            let mut state = self.gate.state.lock().unwrap();
            state.active = state.active.saturating_sub(1);
            state.last_interactive_at = Some(now);
            state.last_was_act = self.is_act;
            if self.is_act {
                state.last_act_finished_at = Some(now);
            }
        }
        self.gate.changed.notify_one();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureWait {
    Now,
    Protected,
    Sleep(std::time::Duration),
}

fn capture_wait_decision(
    now: std::time::Instant,
    target_period: std::time::Duration,
    gate: CaptureGateSnapshot,
    last_valid_received_at: Option<std::time::Instant>,
    last_capture_finished_at: Option<std::time::Instant>,
    last_capture_duration: std::time::Duration,
    last_attempt_failed: bool,
) -> CaptureWait {
    if gate.protected {
        return CaptureWait::Protected;
    }
    if last_attempt_failed && let Some(finished_at) = last_capture_finished_at {
        let retry_delay = target_period.max(CAPTURE_MIN_REST);
        let elapsed = now.saturating_duration_since(finished_at);
        if elapsed < retry_delay {
            return CaptureWait::Sleep(retry_delay - elapsed);
        }
    }
    let Some(received_at) = last_valid_received_at else {
        return CaptureWait::Now;
    };
    let age = now.saturating_duration_since(received_at);
    if gate.active > 0 {
        let budget = CAPTURE_FRESHNESS_CEILING.saturating_sub(age);
        if !budget.is_zero() {
            return CaptureWait::Sleep(budget.min(CAPTURE_MAX_ACTIVE_WAIT));
        }
        return CaptureWait::Now;
    }
    if gate.ready_after_act && age >= CAPTURE_POST_ACT_REFRESH_AGE {
        if gate.last_was_act
            && let Some(finished_at) = gate.last_act_finished_at
        {
            let since_act = now.saturating_duration_since(finished_at);
            if since_act < CAPTURE_POST_ACT_SETTLE {
                return CaptureWait::Sleep(CAPTURE_POST_ACT_SETTLE - since_act);
            }
        }
        return CaptureWait::Now;
    }
    if age < CAPTURE_MAX_DEFER_AGE
        && let Some(interactive_at) = gate.last_interactive_at
    {
        let since_interactive = now.saturating_duration_since(interactive_at);
        if since_interactive < CAPTURE_INTERACTIVE_QUIET {
            let quiet_remaining = CAPTURE_INTERACTIVE_QUIET - since_interactive;
            let defer_budget = CAPTURE_MAX_DEFER_AGE - age;
            return CaptureWait::Sleep(quiet_remaining.min(defer_budget));
        }
    }
    if let Some(finished_at) = last_capture_finished_at {
        let rest = target_period
            .saturating_sub(last_capture_duration)
            .max(CAPTURE_MIN_REST);
        let since_capture = now.saturating_duration_since(finished_at);
        if since_capture < rest {
            return CaptureWait::Sleep(rest - since_capture);
        }
    }
    CaptureWait::Now
}

struct WebRecordingFrame {
    png: Arc<Vec<u8>>,
    sequence: u64,
    received_at: std::time::Instant,
    geometry: Option<Bounds>,
    received_mono_ms: u64,
    captured_mono_ms: Option<u64>,
}

struct WebRecording {
    closed: std::sync::atomic::AtomicBool,
    latest: Arc<Mutex<Option<Result<WebRecordingFrame>>>>,
    gate: Arc<CaptureGate>,
    last_returned_sequence: std::sync::atomic::AtomicU64,
    task: JoinHandle<()>,
}

impl Drop for WebRecording {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[async_trait]
impl qracer_core::adapter::RecordingSource for WebRecording {
    async fn frame(&self) -> Result<qracer_core::adapter::RecordingFrame> {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) || self.task.is_finished() {
            return Err(
                Error::new(ErrorCode::StaleRef, "recording target disconnected")
                    .with_details(json!({"reason":"recording_target_closed"})),
            );
        }
        let (png, sequence, age_ms, geometry, received_mono_ms, captured_mono_ms) = {
            let slot = self.latest.lock().unwrap();
            let frame = slot
                .as_ref()
                .ok_or_else(|| Error::new(ErrorCode::Timeout, "no captured page frame"))?
                .as_ref()
                .map_err(Clone::clone)?;
            let age_ms = frame.received_at.elapsed().as_millis() as u64;
            if age_ms > 500 {
                return Err(
                    Error::new(ErrorCode::Timeout, "fresh page capture is pending")
                        .with_details(json!({"reason":"recording_frame_pending"})),
                );
            }
            (
                Arc::clone(&frame.png),
                frame.sequence,
                age_ms,
                frame.geometry,
                frame.received_mono_ms,
                frame.captured_mono_ms,
            )
        };
        let previous = self
            .last_returned_sequence
            .swap(sequence, std::sync::atomic::Ordering::SeqCst);
        let status = if previous == sequence {
            "cached_recent"
        } else {
            "frame"
        };
        Ok(qracer_core::adapter::RecordingFrame {
            png: (*png).clone(),
            sequence,
            age_ms,
            status: status.into(),
            geometry,
            scale: None,
            occlusion: None,
            drawn_frame: None,
            received_mono_ms: Some(received_mono_ms),
            captured_mono_ms,
        })
    }

    async fn close(&self) -> Result<()> {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.task.abort();
        Ok(())
    }

    fn set_protected(&self, protected: bool) {
        protect_latest(&self.latest, &self.gate, protected);
    }
}

type LatestFrame = Mutex<Option<Result<WebRecordingFrame>>>;

/// Stores a finished capture unless the recording is protected. The flag is
/// read under the frame's lock, which [`protect_latest`] holds while it sets
/// the flag and drops the frame: a capture that finished after protection
/// started is never kept, so no frame of the protected page waits in memory.
fn keep_unless_protected(
    latest: &LatestFrame,
    gate: &CaptureGate,
    captured: Result<WebRecordingFrame>,
) {
    let mut slot = latest.lock().unwrap();
    *slot = if gate.snapshot().protected {
        None
    } else {
        Some(captured)
    };
}

/// Sets the protection under the frame's lock. Turning it on drops the last
/// frame: it shows what is about to be protected and is never returned again
/// (it precedes the privacy boundary).
fn protect_latest(latest: &LatestFrame, gate: &CaptureGate, protected: bool) {
    let mut slot = latest.lock().unwrap();
    gate.set_protected(protected);
    if protected {
        *slot = None;
    }
}
