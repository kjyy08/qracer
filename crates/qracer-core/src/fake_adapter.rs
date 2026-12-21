//! In-process fake adapter for tests. It simulates a small notes app whose
//! whole state lives in the opaque session state, so one instance serves any
//! number of sessions.
//!
//! Target spec (`--target`): a string used as the target identity, or an
//! object with optional `app` (identity), `fail_prepare` (prepare fails with
//! `adapter_failed`) and `escalate` (actions report global input although the
//! table declares otherwise, to exercise the core's outcome check),
//! `no_fingerprint` (the
//! adapter offers no fingerprint) and `send` (a compose area whose "보내기"
//! button sends at once (`ok`), after `send_delay_ms` (`delayed`), changes
//! something else (`changed`) or does nothing (`broken`); "빠른 보내기"
//! always sends) and `human_unavailable` (a `human` press finds no point to
//! press, so it runs semantically or fails) and `batch_stop_at` (a batch
//! stops at that entry as if a person used the app).

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::adapter::{
    ActOutcome, ActRequest, ActTarget, ActionCapability, ActionOp, Adapter, AdapterInfo, Bounds,
    Capabilities, CleanupOutcome, CleanupRequest, FingerprintRequest, InputClass, InputMode, Node,
    OwnedProcess, PermissionDetail, PrepareOutcome, PrepareRequest, Region, Scope, ScrollBy, Shot,
    ShotRequest, Snapshot, SnapshotRequest, Support, TargetIdentity, TargetProfile, Verification,
    WindowPoint, WindowRequest,
};
use crate::batch::{ActBatchOutcome, ActBatchRequest, Deliver, Delivery};
use crate::protocol::{ADAPTER_PROTOCOL_VERSION, Error, ErrorCode, Result};

/// A valid 1x1 PNG.
pub const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0b, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0x0f, 0x04, 0x00,
    0x09, 0xfb, 0x03, 0xfd, 0xfb, 0x5e, 0x6b, 0x2b, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44,
    0xae, 0x42, 0x60, 0x82,
];

pub const BUTTON_NEW: u32 = 2;
pub const TEXTBOX_TITLE: u32 = 4;
pub const SCALE: f64 = 2.0;
pub const BUTTON_SEND: u32 = 61;
pub const BUTTON_QUICK_SEND: u32 = 62;
pub const BUTTON_ARCHIVE_SEND: u32 = 64;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Messages sent so far, including a delayed one whose time has come.
fn sent(state: &Value) -> u64 {
    let due = state["send_due_ms"]
        .as_u64()
        .is_some_and(|due| due <= now_ms());
    state["sent"].as_u64().unwrap_or(0) + u64::from(due)
}

pub struct FakeAdapter;

fn supported(input_class: InputClass, needs_foreground: bool) -> ActionCapability {
    ActionCapability {
        support: Support::Supported,
        input_class,
        needs_foreground,
        point: false,
        human: None,
    }
}

fn pointed(input_class: InputClass) -> ActionCapability {
    ActionCapability {
        point: true,
        ..supported(input_class, false)
    }
}

fn capabilities() -> Capabilities {
    let mut actions = BTreeMap::new();
    actions.insert(
        ActionOp::Press,
        ActionCapability {
            human: Some(InputClass::TargetedInput),
            ..supported(InputClass::Semantic, false)
        },
    );
    actions.insert(ActionOp::SetValue, supported(InputClass::Semantic, false));
    actions.insert(ActionOp::Focus, supported(InputClass::Semantic, false));
    actions.insert(ActionOp::Raise, supported(InputClass::Semantic, true));
    actions.insert(
        ActionOp::TypeText,
        supported(InputClass::TargetedInput, false),
    );
    actions.insert(ActionOp::Key, supported(InputClass::GlobalInput, false));
    actions.insert(ActionOp::SelectText, supported(InputClass::Semantic, false));
    actions.insert(
        ActionOp::ReplaceText,
        supported(InputClass::TargetedInput, false),
    );
    actions.insert(
        ActionOp::Click,
        ActionCapability {
            point: true,
            ..supported(InputClass::TargetedInput, true)
        },
    );
    for op in [
        ActionOp::DoubleClick,
        ActionOp::RightClick,
        ActionOp::Drag,
        ActionOp::Scroll,
    ] {
        actions.insert(op, pointed(InputClass::TargetedInput));
    }
    actions.insert(
        ActionOp::Hover,
        ActionCapability {
            support: Support::Unsupported,
            ..pointed(InputClass::TargetedInput)
        },
    );
    actions.insert(
        ActionOp::Toggle,
        ActionCapability {
            support: Support::Unsupported,
            ..supported(InputClass::Semantic, false)
        },
    );
    actions.insert(
        ActionOp::Select,
        ActionCapability {
            support: Support::PermissionDenied,
            ..supported(InputClass::Semantic, false)
        },
    );
    let mut permission_details = BTreeMap::new();
    permission_details.insert(
        "select".to_owned(),
        PermissionDetail {
            message: "the fake select action needs the imaginary permission".to_owned(),
            details: json!({"permission": "imaginary", "settings": "Fake Settings > Imaginary"}),
        },
    );
    let mut unsupported_details = BTreeMap::new();
    unsupported_details.insert(
        "hover".to_owned(),
        PermissionDetail {
            message: "hover cannot be delivered in the background".to_owned(),
            details: json!({"reason": "background"}),
        },
    );
    Capabilities {
        snapshot: Support::Supported,
        screenshot: Support::Supported,
        actions,
        permission_details,
        unsupported_details,
        partial_details: BTreeMap::new(),
        default_input: InputMode::Semantic,
        batch: Support::Supported,
    }
}

fn node(element: u32, role: &str, name: &str, bounds: [f64; 4]) -> Node {
    Node {
        element,
        role: role.into(),
        name: Some(name.into()),
        bounds: Some(Bounds {
            x: bounds[0],
            y: bounds[1],
            w: bounds[2],
            h: bounds[3],
        }),
        ..Node::default()
    }
}

fn window_frame(state: &Value) -> Bounds {
    Bounds {
        x: 100.0 + state["moved"].as_f64().unwrap_or(0.0),
        y: 100.0,
        w: 200.0,
        h: 150.0,
    }
}

/// The UI for a given state: a window with a "new note" button, a list of
/// notes and, once a note exists, a focused title box.
fn tree(state: &Value, scope: Scope) -> Node {
    let notes = state["notes"].as_u64().unwrap_or(0);
    let mut list = node(3, "list", "메모 목록", [10.0, 60.0, 180.0, 80.0]);
    if let Some(scrolled) = state["scrolled"].as_f64() {
        list.value = Some(format!("scrolled {scrolled}"));
    }
    list.children = (0..notes)
        .map(|i| {
            node(
                10 + i as u32,
                "listitem",
                &format!("메모 {}", i + 1),
                [10.0, 60.0 + 20.0 * i as f64, 180.0, 20.0],
            )
        })
        .collect();
    let title = if state["private_window"] == true {
        "Fake Notes — Private Browsing"
    } else {
        "Fake Notes"
    };
    let mut window = node(1, "window", title, [0.0, 0.0, 200.0, 150.0]);
    let mut button = node(BUTTON_NEW, "button", "새 메모", [10.0, 30.0, 80.0, 24.0]);
    button.actions = vec!["press".into()];
    window.children = vec![button, list];
    if notes > 0 {
        let mut title = node(TEXTBOX_TITLE, "textbox", "제목", [100.0, 30.0, 90.0, 24.0]);
        title.value = state["title"].as_str().map(str::to_owned);
        title.states = vec!["focused".into()];
        // `secure_title`: the box is a password field that reports its
        // value unmasked (the worst case an adapter can hand the core).
        if state["secure_title"] == true {
            title.states.push(crate::privacy::PROTECTED_STATE.into());
        }
        title.actions = vec!["set-value".into(), "focus".into()];
        window.children.push(title);
    }
    if state["menu_open"] == true {
        window
            .children
            .push(node(50, "menu", "컨텍스트 메뉴", [20.0, 40.0, 60.0, 40.0]));
    }
    if let Some(dragged) = state["dragged"].as_str() {
        let mut moved = node(51, "text", "끌어 놓음", [0.0, 0.0, 1.0, 1.0]);
        moved.value = Some(dragged.to_owned());
        window.children.push(moved);
    }
    if state["send"].is_string() {
        let mut compose = node(60, "group", "작성", [10.0, 100.0, 90.0, 40.0]);
        let mut send = node(BUTTON_SEND, "button", "보내기", [12.0, 102.0, 40.0, 16.0]);
        send.actions = vec!["press".into()];
        let mut quick = node(
            BUTTON_QUICK_SEND,
            "button",
            "빠른 보내기",
            [55.0, 102.0, 40.0, 16.0],
        );
        quick.actions = vec!["press".into()];
        compose.children = vec![send, quick];
        let mut archive = node(63, "group", "보관함", [110.0, 100.0, 80.0, 40.0]);
        let mut other = node(
            BUTTON_ARCHIVE_SEND,
            "button",
            "보내기",
            [112.0, 102.0, 40.0, 16.0],
        );
        other.actions = vec!["press".into()];
        archive.children = vec![other];
        window.children.push(compose);
        window.children.push(archive);
        if state["typing"] == true {
            window
                .children
                .push(node(69, "text", "입력 중", [10.0, 142.0, 40.0, 6.0]));
        }
        for i in 0..sent(state) {
            window.children.push(node(
                70 + i as u32,
                "text",
                &format!("보낸 메시지 {}", i + 1),
                [10.0, 144.0, 40.0, 4.0],
            ));
        }
    }
    if scope == Scope::All {
        let mut menubar = node(100, "menubar", "메뉴", [0.0, 0.0, 0.0, 0.0]);
        menubar.bounds = None;
        menubar.region = Some(Region::Menubar);
        let mut item = node(101, "menuitem", "파일", [0.0, 0.0, 0.0, 0.0]);
        item.bounds = None;
        menubar.children = vec![item];
        let mut app = node(99, "application", "Fake Notes", [0.0, 0.0, 0.0, 0.0]);
        app.bounds = None;
        app.children = vec![menubar, window];
        return app;
    }
    window
}

fn hit(root: &Node, point: WindowPoint) -> Option<u32> {
    let mut found = None;
    root.walk(&mut |n| {
        if n.bounds.is_some_and(|b| b.contains(point)) {
            found = Some(n.element);
        }
    });
    found
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

pub fn grey_png(width: u32, height: u32) -> Vec<u8> {
    let mut raw = Vec::new();
    for _ in 0..height {
        raw.push(0);
        raw.extend(std::iter::repeat_n(0x80u8, width as usize));
    }
    let mut zlib = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65_535).collect();
    for (i, block) in blocks.iter().enumerate() {
        zlib.push(u8::from(i + 1 == blocks.len()));
        let len = block.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut png = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    let mut chunk = |kind: &[u8], data: &[u8]| {
        png.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend_from_slice(data);
        png.extend_from_slice(&body);
        png.extend_from_slice(&crc32(&body).to_be_bytes());
    };
    let mut header = Vec::new();
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 0, 0, 0, 0]);
    chunk(b"IHDR", &header);
    chunk(b"IDAT", &zlib);
    chunk(b"IEND", &[]);
    png
}

struct FakeDelivery<'a> {
    adapter: &'a FakeAdapter,
    stop_at: Option<u64>,
    next: u64,
}

#[async_trait]
impl Deliver for FakeDelivery<'_> {
    async fn deliver(&mut self, delivery: Delivery) -> Result<Option<ActOutcome>> {
        let index = self.next;
        self.next += 1;
        if self.stop_at == Some(index) {
            return Err(Error::adapter_failed(
                "a person used the app; the rest of the batch was not sent",
            )
            .with_details(json!({
                "reason": "user_intervention",
                "action_dispatched": false,
                "intervention": {"kind": "pointer", "basis": "fake"},
            })));
        }
        match delivery {
            Delivery::Act(act) => self.adapter.act(*act).await.map(Some),
            Delivery::Wait(pause) => {
                std::thread::sleep(pause);
                Ok(None)
            }
        }
    }
}

#[async_trait]
impl Adapter for FakeAdapter {
    fn describe(&self) -> AdapterInfo {
        AdapterInfo {
            prepare_options: Default::default(),
            name: "fake".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            protocol: ADAPTER_PROTOCOL_VERSION,
            capabilities: capabilities(),
        }
    }

    async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome> {
        if req.target["fail_prepare"] == true {
            return Err(Error::adapter_failed("fake target refused to start")
                .with_details(json!({"reason": "fake_refused"})));
        }
        let identity = req
            .target
            .as_str()
            .or_else(|| req.target["app"].as_str())
            .unwrap_or("fake-notes")
            .to_owned();
        Ok(PrepareOutcome {
            target: TargetIdentity {
                identity,
                version: Some("1.0".into()),
            },
            state: json!({
                "notes": 0,
                "title": null,
                "escalate": req.target["escalate"] == true,
                "human_unavailable": req.target["human_unavailable"] == true,
                "no_fingerprint": req.target["no_fingerprint"] == true,
                "send": req.target["send"],
                "send_delay_ms": req.target["send_delay_ms"],
                "secure_title": req.target["secure_title"] == true,
                "private_window": req.target["private_window"] == true,
                "batch_stop_at": req.target["batch_stop_at"],
            }),
            // Tests start a process themselves and have the fake report it
            // as launched, to exercise the daemon's crash recovery.
            owned: req.target["owned_pid"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .map(|pid| OwnedProcess {
                    pid,
                    group: req.target["owned_group"] == true,
                    temp_dirs: req.target["owned_dir"]
                        .as_str()
                        .map(std::path::PathBuf::from)
                        .into_iter()
                        .collect(),
                })
                .into_iter()
                .collect(),
            profile: Some(TargetProfile {
                toolkit: "fake".into(),
                evidence: vec!["built-in test adapter".into()],
                capabilities: None,
                traits: Value::Null,
            }),
        })
    }

    async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot> {
        Ok(Snapshot {
            root: tree(&req.state, req.scope.unwrap_or_default()),
            truncated: false,
            state: None,
        })
    }

    async fn act(&self, req: ActRequest) -> Result<ActOutcome> {
        let mut state = req.state.clone();
        let current = tree(&state, Scope::Content);
        let element = match req.target {
            ActTarget::Element { element } => {
                if current.find(element).is_none() {
                    return Err(Error::new(
                        ErrorCode::StaleRef,
                        format!("element e{element} no longer exists"),
                    ));
                }
                element
            }
            ActTarget::Point { point } => hit(
                &current,
                WindowPoint {
                    x: point.x,
                    y: point.y,
                },
            )
            .ok_or_else(|| {
                Error::adapter_failed("the point is outside the fake window")
                    .with_details(json!({"reason": "outside_window"}))
            })?,
        };
        let mut declared = capabilities().actions[&req.op].for_input(req.input);
        let mut fallback_reason = None;
        if req.input == InputMode::Human
            && declared.human.is_some()
            && state["human_unavailable"] == true
        {
            if !req.fallback {
                return Err(Error::adapter_failed(format!(
                    "{} on e{element}: no point to press",
                    req.op.as_str()
                ))
                .with_details(json!({"reason": "human_path_unavailable", "cause": "no_frame"})));
            }
            declared = capabilities().actions[&req.op];
            fallback_reason = Some("no_frame".to_owned());
        }
        // A text range is selected semantically even when the text is typed.
        let input_path =
            if declared.input_class == InputClass::Semantic || req.op == ActionOp::ReplaceText {
                InputMode::Semantic
            } else {
                InputMode::Human
            };
        if req.op == ActionOp::ReplaceText && req.input == InputMode::Human {
            fallback_reason = Some("selection_by_accessibility".to_owned());
        }
        if req.op == ActionOp::ReplaceText && req.input == InputMode::Human && !req.fallback {
            return Err(Error::adapter_failed(
                "replace-text selects semantically, and --no-fallback forbids that",
            )
            .with_details(
                json!({"reason": "human_path_unavailable", "cause": "selection_is_semantic"}),
            )
            .before_dispatch());
        }
        let mut verification = None;
        match (req.op, element) {
            (ActionOp::Press | ActionOp::Click | ActionOp::DoubleClick, BUTTON_NEW) => {
                let clicks = if req.op == ActionOp::DoubleClick {
                    2
                } else {
                    1
                };
                state["notes"] = json!(state["notes"].as_u64().unwrap_or(0) + clicks);
            }
            (ActionOp::Press | ActionOp::Click, BUTTON_SEND) => {
                match state["send"].as_str() {
                    Some("delayed") => {
                        let delay = state["send_delay_ms"].as_u64().unwrap_or(600);
                        state["sent"] = json!(sent(&state));
                        state["send_due_ms"] = json!(now_ms() + delay);
                    }
                    Some("changed") => state["typing"] = json!(true),
                    Some("broken") => {}
                    _ => state["sent"] = json!(sent(&state) + 1),
                }
                state["send_presses"] = json!(state["send_presses"].as_u64().unwrap_or(0) + 1);
            }
            (ActionOp::Press | ActionOp::Click, BUTTON_QUICK_SEND) => {
                state["sent"] = json!(sent(&state) + 1);
                if let Some(map) = state.as_object_mut() {
                    map.remove("send_due_ms");
                }
            }
            (ActionOp::SetValue, TEXTBOX_TITLE) => {
                state["title"] = json!(req.value);
                verification = Some(Verification {
                    value_after: req.value.clone(),
                    ..Verification::verified("value_read_back")
                });
            }
            (ActionOp::SelectText | ActionOp::ReplaceText, TEXTBOX_TITLE) => {
                // The title box as a text field: the place is found by its
                // context and the text is read back, as the real adapters do.
                let edit = crate::text_edit::TextEdit::parse(req.op, req.value.as_deref())?;
                let content = state["title"].as_str().unwrap_or_default().to_owned();
                let range = edit.locate(&content)?;
                if let Some(with) = &edit.with {
                    state["title"] = json!(crate::text_edit::splice(&content, range, with));
                }
                state["selection"] = json!([range.start, range.len]);
                verification = Some(Verification::verified("value_read_back"));
            }
            (ActionOp::SetValue, element) => {
                return Err(Error::adapter_failed(format!(
                    "element e{element} is not editable"
                )));
            }
            (ActionOp::RightClick, _) => state["menu_open"] = json!(true),
            (ActionOp::Raise, _) => {
                state["moved"] = json!(state["moved"].as_f64().unwrap_or(0.0) + 40.0);
            }
            (ActionOp::Scroll, _) => {
                let dy = match req.scroll {
                    Some(ScrollBy::Delta { dy, .. }) => dy,
                    Some(ScrollBy::Pages(pages)) => pages * 80.0,
                    None => {
                        return Err(Error::invalid_args("scroll needs a delta or pages"));
                    }
                };
                state["scrolled"] = json!(state["scrolled"].as_f64().unwrap_or(0.0) + dy);
            }
            (ActionOp::Drag, _) => {
                let to = req
                    .to
                    .ok_or_else(|| Error::invalid_args("drag needs a destination"))?;
                state["dragged"] = json!(format!("e{element} to {},{}", to.x, to.y));
            }
            _ => {}
        }
        let input_class = if state["escalate"] == true {
            InputClass::GlobalInput
        } else {
            declared.input_class
        };
        Ok(ActOutcome {
            input_class,
            foreground_switched: declared.needs_foreground,
            focus_change_observed: Some(declared.needs_foreground),
            detail: json!({"element": element}),
            state: Some(state),
            verification,
            input_path: Some(input_path),
            fallback_reason,
        })
    }

    async fn act_batch(&self, req: ActBatchRequest) -> Result<ActBatchOutcome> {
        let mut delivery = FakeDelivery {
            adapter: self,
            stop_at: req.state["batch_stop_at"].as_u64(),
            next: 0,
        };
        crate::batch::run_sequence(&req, &mut delivery).await
    }

    async fn screenshot(&self, req: ShotRequest) -> Result<Shot> {
        let frame = window_frame(&req.state);
        let png = grey_png((frame.w * SCALE) as u32, (frame.h * SCALE) as u32);
        std::fs::write(&req.dest, png)
            .map_err(|e| Error::adapter_failed(format!("cannot write screenshot: {e}")))?;
        Ok(Shot {
            capture: None,
            path: req.dest,
            scale: Some(SCALE),
            window: Some(frame),
            window_id: None,
            region: None,
            annotated: None,
        })
    }

    async fn cleanup(&self, req: CleanupRequest) -> Result<CleanupOutcome> {
        let restored = if req.state["moved"].as_f64().is_some_and(|m| m != 0.0) {
            vec![
                json!({"what": "window position", "to": {"x": 100.0, "y": 100.0}, "restored": true}),
            ]
        } else {
            Vec::new()
        };
        Ok(CleanupOutcome {
            released: vec!["fake notes app".into()],
            restored,
        })
    }

    async fn window(&self, req: WindowRequest) -> Result<Option<Bounds>> {
        Ok(Some(window_frame(&req.state)))
    }

    async fn fingerprint(&self, req: FingerprintRequest) -> Result<Option<Value>> {
        if req.state["no_fingerprint"] == true {
            return Ok(None);
        }
        let root = tree(&req.state, Scope::Content);
        let mut window = Vec::new();
        root.walk(&mut |n| {
            window.push((n.element, n.role.clone(), n.name.clone(), n.value.clone()))
        });
        let element = req.element.map(|e| {
            root.find(e).map_or(
                json!({"gone": true}),
                |n| json!({"name": n.name, "value": n.value, "states": n.states}),
            )
        });
        let mut fingerprint =
            json!({"window": {"nodes": window.len(), "digest": format!("{window:?}")}});
        if let Some(element) = element {
            fingerprint["element"] = element;
        }
        Ok(Some(fingerprint))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grey_png_is_a_png_of_that_size() {
        let png = grey_png(400, 300);
        assert_eq!(crate::evidence::png_size(&png), Some((400, 300)));
    }
}
