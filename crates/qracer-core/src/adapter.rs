//! The adapter contract: what every surface (external executable, web, macOS,
//! Windows) implements, its capability table and the focus policy the core
//! enforces before and after each action.

use std::collections::BTreeMap;
use std::path::PathBuf;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::protocol::{Error, ErrorCode, Result};
use crate::session::SessionId;

/// Whether an operation can be used on this adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Support {
    Supported,
    /// Runs, but does not do everything the action means for a person;
    /// `partial_details` says what is missing.
    Partial,
    Unsupported,
    PermissionDenied,
}

/// Which path an action takes to the target.
///
/// * `human` — the input events a person's mouse and keyboard produce,
///   delivered to the target only (pointer moves, presses, releases, keys).
/// * `semantic` — the accessibility/DOM action on the element.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InputMode {
    Human,
    #[default]
    Semantic,
}

impl InputMode {
    pub fn as_str(self) -> &'static str {
        match self {
            InputMode::Human => "human",
            InputMode::Semantic => "semantic",
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "human" => Ok(InputMode::Human),
            "semantic" => Ok(InputMode::Semantic),
            other => Err(Error::invalid_args(format!(
                "unknown input {other:?}; known inputs: human, semantic"
            ))),
        }
    }
}

/// How an action reaches the target.
///
/// * `semantic` — an accessibility/DOM action on the element (AX action, UIA pattern, CDP call).
/// * `targeted-input` — synthetic input delivered to the target process or window only.
/// * `global-input` — input injected into the shared system input stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InputClass {
    Semantic,
    TargetedInput,
    GlobalInput,
}

/// Actions `qracer act --op` can request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActionOp {
    Press,
    SetValue,
    Focus,
    Toggle,
    Select,
    TypeText,
    Key,
    Click,
    ScrollIntoView,
    Increment,
    Decrement,
    ShowMenu,
    Confirm,
    Cancel,
    Raise,
    Hover,
    DoubleClick,
    RightClick,
    Drag,
    Scroll,
    SelectText,
    ReplaceText,
}

impl ActionOp {
    pub const ALL: [ActionOp; 22] = [
        ActionOp::Press,
        ActionOp::SetValue,
        ActionOp::Focus,
        ActionOp::Toggle,
        ActionOp::Select,
        ActionOp::TypeText,
        ActionOp::Key,
        ActionOp::Click,
        ActionOp::ScrollIntoView,
        ActionOp::Increment,
        ActionOp::Decrement,
        ActionOp::ShowMenu,
        ActionOp::Confirm,
        ActionOp::Cancel,
        ActionOp::Raise,
        ActionOp::Hover,
        ActionOp::DoubleClick,
        ActionOp::RightClick,
        ActionOp::Drag,
        ActionOp::Scroll,
        ActionOp::SelectText,
        ActionOp::ReplaceText,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ActionOp::Press => "press",
            ActionOp::SetValue => "set-value",
            ActionOp::Focus => "focus",
            ActionOp::Toggle => "toggle",
            ActionOp::Select => "select",
            ActionOp::TypeText => "type-text",
            ActionOp::Key => "key",
            ActionOp::Click => "click",
            ActionOp::ScrollIntoView => "scroll-into-view",
            ActionOp::Increment => "increment",
            ActionOp::Decrement => "decrement",
            ActionOp::ShowMenu => "show-menu",
            ActionOp::Confirm => "confirm",
            ActionOp::Cancel => "cancel",
            ActionOp::Raise => "raise",
            ActionOp::Hover => "hover",
            ActionOp::DoubleClick => "double-click",
            ActionOp::RightClick => "right-click",
            ActionOp::Drag => "drag",
            ActionOp::Scroll => "scroll",
            ActionOp::SelectText => "select-text",
            ActionOp::ReplaceText => "replace-text",
        }
    }

    pub fn takes_point(self) -> bool {
        matches!(
            self,
            ActionOp::Click
                | ActionOp::DoubleClick
                | ActionOp::RightClick
                | ActionOp::Hover
                | ActionOp::Drag
                | ActionOp::Scroll
        )
    }

    /// The actions that take a screenshot point (`--at`).
    pub fn point_ops() -> Vec<&'static str> {
        ActionOp::ALL
            .into_iter()
            .filter(|op| op.takes_point())
            .map(ActionOp::as_str)
            .collect()
    }

    /// Whether the action needs `--value`.
    pub fn takes_value(self) -> bool {
        matches!(
            self,
            ActionOp::SetValue
                | ActionOp::TypeText
                | ActionOp::Key
                | ActionOp::Select
                | ActionOp::SelectText
                | ActionOp::ReplaceText
        )
    }

    pub fn parse(text: &str) -> Result<Self> {
        ActionOp::ALL
            .into_iter()
            .find(|op| op.as_str() == text)
            .ok_or_else(|| {
                let known: Vec<&str> = ActionOp::ALL.iter().map(|op| op.as_str()).collect();
                Error::invalid_args(format!(
                    "unknown action {text:?}; known actions: {}",
                    known.join(", ")
                ))
            })
    }
}

/// Capability of one action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionCapability {
    pub support: Support,
    pub input_class: InputClass,
    pub needs_foreground: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub point: bool,
    /// The input class the action uses on the `human` path; `None` when the
    /// action has no human path and always runs as declared above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human: Option<InputClass>,
}

impl ActionCapability {
    /// The capability as it applies to a request on `mode`.
    pub fn for_input(self, mode: InputMode) -> Self {
        match (mode, self.human) {
            (InputMode::Human, Some(class)) => ActionCapability {
                input_class: class,
                ..self
            },
            _ => self,
        }
    }
}

/// Why an entry of the table is `permission_denied`: the message and
/// details the core returns when it refuses a request for that entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDetail {
    pub message: String,
    #[serde(default)]
    pub details: Value,
}

/// Capability table an adapter reports from `describe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub snapshot: Support,
    pub screenshot: Support,
    /// Actions missing from the table are unsupported.
    #[serde(default)]
    pub actions: BTreeMap<ActionOp, ActionCapability>,
    /// For `permission_denied` entries, keyed by `snapshot`, `screenshot` or
    /// an action name: what the refusal says (which permission, where to
    /// grant it). Optional; without it the refusal is generic.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub permission_details: BTreeMap<String, PermissionDetail>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unsupported_details: BTreeMap<String, PermissionDetail>,
    /// For `partial` entries: what the action leaves out.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub partial_details: BTreeMap<String, PermissionDetail>,
    /// The input path an `act` without `--input` takes.
    #[serde(default)]
    pub default_input: InputMode,
    /// Whether several inputs can be sent as one action
    /// ([`Adapter::act_batch`]).
    #[serde(default = "batch_unsupported")]
    pub batch: Support,
}

fn batch_unsupported() -> Support {
    Support::Unsupported
}

impl Capabilities {
    /// The `permission_denied` error for entry `key` (`snapshot`,
    /// `screenshot` or an action name): the adapter's message and details
    /// when the table has them, else `fallback`.
    pub fn permission_denied(&self, key: &str, fallback: String) -> Error {
        match self.permission_details.get(key) {
            Some(detail) => Error::new(ErrorCode::PermissionDenied, detail.message.clone())
                .with_details(detail.details.clone()),
            None => Error::new(ErrorCode::PermissionDenied, fallback),
        }
    }

    pub fn unsupported(&self, key: &str, fallback: String) -> Error {
        match self.unsupported_details.get(key) {
            Some(detail) => Error::new(ErrorCode::Unsupported, detail.message.clone())
                .with_details(detail.details.clone()),
            None => Error::new(ErrorCode::Unsupported, fallback),
        }
    }
}

/// Focus policy for one action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FocusPolicy {
    /// Only actions that neither use global input nor need the foreground.
    #[default]
    Strict,
    /// `--allow-foreground` was given.
    AllowForeground,
}

impl FocusPolicy {
    pub fn from_allow_foreground(allow: bool) -> Self {
        if allow {
            FocusPolicy::AllowForeground
        } else {
            FocusPolicy::Strict
        }
    }
}

/// Decides, before the adapter is called, whether `op` may run under `policy`
/// on the `input` path. Returns the capability for that path.
pub fn check_action(
    capabilities: &Capabilities,
    op: ActionOp,
    policy: FocusPolicy,
    input: InputMode,
) -> Result<ActionCapability> {
    let unsupported = || {
        capabilities.unsupported(
            op.as_str(),
            format!("this adapter does not support the {} action", op.as_str()),
        )
    };
    let Some(capability) = capabilities.actions.get(&op).copied() else {
        return Err(unsupported());
    };
    let capability = capability.for_input(input);
    match capability.support {
        Support::Supported | Support::Partial => {}
        Support::Unsupported => {
            return Err(unsupported());
        }
        Support::PermissionDenied => {
            return Err(capabilities.permission_denied(
                op.as_str(),
                format!(
                    "the {} action needs a permission the adapter does not have",
                    op.as_str()
                ),
            ));
        }
    }
    let invasive = capability.input_class == InputClass::GlobalInput || capability.needs_foreground;
    if invasive && policy == FocusPolicy::Strict {
        return Err(Error::new(
            ErrorCode::FocusRequired,
            format!(
                "the {} action is {}{}; pass --allow-foreground to permit it",
                op.as_str(),
                input_class_name(capability.input_class),
                if capability.needs_foreground {
                    " and needs the target in the foreground"
                } else {
                    ""
                }
            ),
        )
        .with_details(serde_json::json!({
            "op": op,
            "input_class": capability.input_class,
            "needs_foreground": capability.needs_foreground,
        })));
    }
    Ok(capability)
}

pub fn check_point(capability: &ActionCapability, op: ActionOp, protocol: u32) -> Result<()> {
    if !op.takes_point() || !capability.point || protocol < 2 {
        return Err(with_point_target_guidance(
            Error::new(
                ErrorCode::Unsupported,
                format!(
                    "this adapter does not take a screenshot point for the {} action",
                    op.as_str()
                ),
            )
            .with_details(serde_json::json!({"reason": "point_target_unsupported", "op": op})),
        ));
    }
    Ok(())
}

pub const POINT_TARGET_HINT: &str = "pass --ref from the latest snapshot for this action; to aim at \
     pixels, use an action listed in point_ops with --at (for example click), then take a new \
     snapshot for the ref";

/// Adds what a `point_target_unsupported` refusal needs for the next request:
/// the actions that take a point and how to target this one instead.
pub fn with_point_target_guidance(mut error: Error) -> Error {
    if !error.details.is_object() {
        error.details = serde_json::json!({});
    }
    error.details["point_ops"] = serde_json::json!(ActionOp::point_ops());
    error.details["hint"] = serde_json::json!(POINT_TARGET_HINT);
    error
}

/// Checks, after the adapter returned, that it kept the contract it declared:
/// it must not escalate to a more invasive input class than its capability
/// table says (no silent fallback to global input), and it must not switch the
/// foreground under the strict policy.
pub fn check_outcome(
    declared: &ActionCapability,
    policy: FocusPolicy,
    outcome: &ActOutcome,
) -> Result<()> {
    if outcome.input_class > declared.input_class {
        return Err(Error::adapter_failed(format!(
            "adapter declared input class {} but reported {}",
            input_class_name(declared.input_class),
            input_class_name(outcome.input_class)
        ))
        .with_details(serde_json::json!({
            "declared": declared.input_class,
            "reported": outcome.input_class,
        })));
    }
    if outcome.foreground_switched && policy == FocusPolicy::Strict {
        // The outcome's detail says how and, where the adapter knows,
        // which processes were in front before and after.
        return Err(Error::adapter_failed(
            "adapter switched the foreground although the strict focus policy was in effect",
        )
        .with_details(serde_json::json!({
            "reason": "foreground_switched",
            "detail": outcome.detail,
        })));
    }
    Ok(())
}

fn input_class_name(class: InputClass) -> &'static str {
    match class {
        InputClass::Semantic => "semantic",
        InputClass::TargetedInput => "targeted-input",
        InputClass::GlobalInput => "global-input",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "match", content = "value", rename_all = "snake_case")]
pub enum IdentityPattern {
    Exact(Value),
    PrefixOf(String),
    Any(Vec<IdentityPattern>),
    Fields(std::collections::BTreeMap<String, IdentityPattern>),
}

impl IdentityPattern {
    pub fn from_target(value: &Value) -> Self {
        match value {
            Value::Object(fields) => Self::Fields(
                fields
                    .iter()
                    .map(|(key, value)| (key.clone(), Self::from_target(value)))
                    .collect(),
            ),
            _ => Self::Exact(value.clone()),
        }
    }

    pub fn matches(&self, value: &Value) -> bool {
        match self {
            Self::Exact(expected) => expected == value,
            Self::Any(patterns) => patterns.iter().any(|pattern| pattern.matches(value)),
            Self::PrefixOf(observed) => value
                .as_str()
                .is_some_and(|prefix| observed.starts_with(prefix)),
            Self::Fields(fields) => value.as_object().is_some_and(|expected| {
                !expected.is_empty()
                    && expected.iter().all(|(key, value)| {
                        fields
                            .get(key)
                            .is_some_and(|pattern| pattern.matches(value))
                    })
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum Diagnostic {
    Warning(crate::protocol::Warning),
    Other(Value),
}

impl Diagnostic {
    pub fn warning(self) -> Option<crate::protocol::Warning> {
        match self {
            Self::Warning(warning) => Some(warning),
            Self::Other(_) => None,
        }
    }
}

/// What `describe` returns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterInfo {
    #[serde(default)]
    pub prepare_options: std::collections::BTreeMap<String, Vec<String>>,
    pub name: String,
    pub version: String,
    pub protocol: u32,
    pub capabilities: Capabilities,
}

/// Session context passed to every adapter call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContext {
    pub id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_id: Option<String>,
}

/// Identity of the target the adapter connected to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetIdentity {
    pub identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrepareRequest {
    pub session: SessionContext,
    /// Adapter-specific target spec (URL, bundle id, process name, ...).
    pub target: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrepareOutcome {
    pub target: TargetIdentity,
    /// Opaque adapter state handed back on every later call of this session.
    #[serde(default)]
    pub state: Value,
    /// Processes this prepare started (never ones it attached to). The
    /// daemon records them in `run/owned.json` so that the next daemon can
    /// end them if this one dies without cleaning up. External adapters
    /// cannot declare any: the field is dropped from their replies.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owned: Vec<OwnedProcess>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<TargetProfile>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetProfile {
    pub toolkit: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub traits: Value,
}

/// A process an adapter started for a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedProcess {
    pub pid: u32,
    /// `pid` leads its own process group, which is ended as a whole (Unix).
    #[serde(default)]
    pub group: bool,
    /// Temporary directories the process used, removed with it. Only
    /// absolute paths named `qracer-*` directly in the temp directory are
    /// ever removed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub temp_dirs: Vec<std::path::PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotRequest {
    pub session: SessionContext,
    pub state: Value,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_nodes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Bounds {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Bounds {
    pub fn center(&self) -> WindowPoint {
        WindowPoint {
            x: self.x + self.w / 2.0,
            y: self.y + self.h / 2.0,
        }
    }

    pub fn contains(&self, point: WindowPoint) -> bool {
        point.x >= self.x
            && point.y >= self.y
            && point.x < self.x + self.w
            && point.y < self.y + self.h
    }

    pub fn moved_from(&self, other: &Bounds, tolerance: f64) -> bool {
        [
            (self.x, other.x),
            (self.y, other.y),
            (self.w, other.w),
            (self.h, other.h),
        ]
        .into_iter()
        .any(|(a, b)| (a - b).abs() > tolerance)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct WindowPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Region {
    #[default]
    Content,
    Menubar,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    #[default]
    Content,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RegionCounts {
    pub content_nodes: usize,
    pub menubar_nodes: usize,
    pub system_nodes: usize,
}

/// One node of an accessibility tree. `element` is the `n` of `e<n>` and must
/// be unique within one snapshot.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Node {
    pub element: u32,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Node>,
    /// Platform identifiers of the element, passed through as they are
    /// (the Windows adapter: `automation_id`, `control_type`, `class_name`
    /// and the supported `patterns`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Bounds>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<Region>,
}

impl Node {
    pub fn region_counts(&self) -> RegionCounts {
        fn visit(node: &Node, inherited: Region, counts: &mut RegionCounts) {
            let region = node.region.unwrap_or(inherited);
            match region {
                Region::Content => counts.content_nodes += 1,
                Region::Menubar => counts.menubar_nodes += 1,
                Region::System => counts.system_nodes += 1,
            }
            for child in &node.children {
                visit(child, region, counts);
            }
        }
        let mut counts = RegionCounts::default();
        visit(self, Region::Content, &mut counts);
        counts
    }

    pub fn find(&self, element: u32) -> Option<&Node> {
        if self.element == element {
            return Some(self);
        }
        self.children.iter().find_map(|child| child.find(element))
    }

    /// Number of nodes in this subtree.
    pub fn count(&self) -> usize {
        1 + self.children.iter().map(Node::count).sum::<usize>()
    }

    /// Visits nodes depth-first, pre-order.
    pub fn walk<'a>(&'a self, visit: &mut impl FnMut(&'a Node)) {
        visit(self);
        for child in &self.children {
            child.walk(visit);
        }
    }

    /// Returns a copy limited to `depth` levels below the root and at most
    /// `max_nodes` nodes in pre-order, and whether anything was cut.
    pub fn limited(&self, max_nodes: Option<u32>, depth: Option<u32>) -> (Node, bool) {
        let mut budget = max_nodes.map_or(usize::MAX, |n| n.max(1) as usize);
        let mut truncated = false;
        let node = self.limited_inner(depth, &mut budget, &mut truncated);
        (node, truncated)
    }

    fn limited_inner(&self, depth: Option<u32>, budget: &mut usize, truncated: &mut bool) -> Node {
        *budget -= 1;
        let mut copy = Node {
            children: Vec::new(),
            ..self.clone()
        };
        if depth == Some(0) {
            *truncated |= !self.children.is_empty();
            return copy;
        }
        for child in &self.children {
            if *budget == 0 {
                *truncated = true;
                break;
            }
            copy.children
                .push(child.limited_inner(depth.map(|d| d - 1), budget, truncated));
        }
        copy
    }

    pub fn from_ref_value(value: &Value) -> crate::protocol::Result<Node> {
        fn normalize(value: &Value) -> crate::protocol::Result<Value> {
            let mut value = value.clone();
            let reference: crate::session::ElementRef = value["ref"]
                .as_str()
                .ok_or_else(|| Error::invalid_args("snapshot node has no ref"))?
                .parse()?;
            value["element"] = serde_json::json!(reference.element);
            if let Some(children) = value.get_mut("children").and_then(Value::as_array_mut) {
                for child in children {
                    *child = normalize(child)?;
                }
            }
            Ok(value)
        }
        serde_json::from_value(normalize(value)?).map_err(|e| Error::invalid_args(e.to_string()))
    }

    /// JSON form handed to agents: every node carries its `@<generation>:e<n>` ref.
    pub fn to_ref_value(&self, generation: u64) -> Value {
        let mut value = serde_json::json!({
            "ref": crate::session::ElementRef::new(generation, self.element).to_string(),
            "role": self.role,
        });
        if let Some(name) = &self.name {
            value["name"] = Value::from(name.as_str());
        }
        if let Some(v) = &self.value {
            value["value"] = Value::from(v.as_str());
        }
        if !self.states.is_empty() {
            value["states"] = serde_json::json!(self.states);
        }
        if let Some(platform) = &self.platform {
            value["platform"] = platform.clone();
        }
        if let Some(bounds) = &self.bounds {
            value["bounds"] = serde_json::json!(bounds);
        }
        if !self.actions.is_empty() {
            value["actions"] = serde_json::json!(self.actions);
        }
        if let Some(region) = &self.region {
            value["region"] = serde_json::json!(region);
        }
        if !self.children.is_empty() {
            value["children"] = Value::Array(
                self.children
                    .iter()
                    .map(|c| c.to_ref_value(generation))
                    .collect(),
            );
        }
        value
    }

    /// Returns the first duplicated element number, if any.
    pub fn duplicate_element(&self) -> Option<u32> {
        let mut seen = std::collections::HashSet::new();
        let mut duplicate = None;
        self.walk(&mut |node| {
            if duplicate.is_none() && !seen.insert(node.element) {
                duplicate = Some(node.element);
            }
        });
        duplicate
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub root: Node,
    /// The adapter left nodes out (its own node or time limit); the core
    /// reports the snapshot as truncated.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Replacement adapter state, if the adapter wants to update it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ActTarget {
    Element { element: u32 },
    Point { point: ShotPointTarget },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ShotPointTarget {
    pub x: f64,
    pub y: f64,
    pub window: Bounds,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollBy {
    Delta { dx: f64, dy: f64 },
    Pages(f64),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActRequest {
    pub session: SessionContext,
    pub state: Value,
    pub generation: u64,
    #[serde(flatten)]
    pub target: ActTarget,
    pub op: ActionOp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub focus_policy: FocusPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<WindowPoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll: Option<ScrollBy>,
    #[serde(default)]
    pub input: InputMode,
    /// On the `human` path, whether an action with no human route may run
    /// semantically instead (reported as `semantic_fallback`).
    #[serde(default = "fallback_allowed")]
    pub fallback: bool,
    /// Whether the adapter may run its own post-action effect observation.
    /// Set to `false` when the daemon is already checking `--expect` or
    /// `--require-effect` so the adapter does not walk the tree redundantly.
    #[serde(default = "observe_effect_default", skip_serializing_if = "is_true")]
    pub observe_effect: bool,
}

fn fallback_allowed() -> bool {
    true
}

fn observe_effect_default() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

impl ActRequest {
    pub fn element(&self) -> Result<u32> {
        match self.target {
            ActTarget::Element { element } => Ok(element),
            ActTarget::Point { .. } => Err(Error::new(
                ErrorCode::Unsupported,
                format!(
                    "the {} action needs an element ref, not a screenshot point",
                    self.op.as_str()
                ),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Verified,
    NotMet,
    Unchanged,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Changed,
    NoChange,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Verification {
    pub verdict: Verdict,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub basis: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_changed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_changed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_input_events: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<Effect>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effect_basis: Vec<String>,
}

impl Verification {
    pub fn unknown() -> Self {
        Verification {
            verdict: Verdict::Unknown,
            basis: Vec::new(),
            tree_changed: None,
            value_after: None,
            focus_changed: None,
            global_input_events: None,
            effect: None,
            effect_basis: Vec::new(),
        }
    }

    pub fn verified(basis: &str) -> Self {
        Verification {
            verdict: Verdict::Verified,
            basis: vec![basis.to_owned()],
            ..Verification::unknown()
        }
    }

    pub fn combine(
        adapter: Option<Verification>,
        tree_changed: Option<bool>,
        expect_met: Option<bool>,
    ) -> Self {
        let mut merged = adapter.unwrap_or_else(Verification::unknown);
        if tree_changed.is_some() {
            merged.tree_changed = tree_changed;
        }
        if expect_met == Some(false) {
            merged.verdict = Verdict::NotMet;
            merged.basis = vec!["expect_not_met".to_owned()];
            return merged;
        }
        if merged.verdict == Verdict::Verified {
            return merged;
        }
        if expect_met == Some(true) {
            merged.verdict = Verdict::Verified;
            merged.basis.push("expect_met".to_owned());
        } else if tree_changed == Some(false) {
            merged.verdict = Verdict::Unchanged;
            merged.basis.push("tree_unchanged".to_owned());
        }
        merged
    }

    pub fn with_effect(mut self, effect: Effect, mut basis: Vec<String>, stale: bool) -> Self {
        let effect = if stale && effect != Effect::Changed {
            basis.push("observation_stale".to_owned());
            Effect::Unknown
        } else {
            effect
        };
        self.effect = Some(effect);
        self.effect_basis = basis;
        self
    }
}

pub fn effect_of_tree(tree_changed: Option<bool>) -> (Effect, Vec<String>) {
    match tree_changed {
        Some(true) => (Effect::Changed, vec!["tree".to_owned()]),
        Some(false) => (Effect::NoChange, vec!["tree".to_owned()]),
        None => (Effect::Unknown, Vec::new()),
    }
}

pub fn fingerprint_changes(before: &Value, after: &Value) -> Option<Vec<String>> {
    let (Some(before), Some(after)) = (before.as_object(), after.as_object()) else {
        return None;
    };
    let comparable = |v: &Value| v.get("comparable") != Some(&Value::Bool(false));
    let mut compared = false;
    let mut changed = Vec::new();
    for (key, old) in before {
        let Some(new) = after.get(key) else { continue };
        if !comparable(old) || !comparable(new) {
            continue;
        }
        compared = true;
        if old != new {
            changed.push(key.clone());
        }
    }
    compared.then_some(changed)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FingerprintRequest {
    pub session: SessionContext,
    pub state: Value,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActOutcome {
    pub input_class: InputClass,
    pub foreground_switched: bool,
    /// `None` when the adapter cannot observe focus changes.
    #[serde(default)]
    pub focus_change_observed: Option<bool>,
    #[serde(default)]
    pub detail: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<Verification>,
    /// The path the action actually took. `None`: the adapter does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_path: Option<InputMode>,
    /// Why a `human` request ran semantically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowRequest {
    pub session: SessionContext,
    pub state: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShotRequest {
    pub session: SessionContext,
    pub state: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<u32>,
    /// Where the core wants the PNG. An adapter may write elsewhere and return
    /// that path; the core then copies it here.
    pub dest: PathBuf,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_system_capture: bool,
}

impl ShotRequest {
    pub fn annotated_dest(&self) -> PathBuf {
        annotated_path(&self.dest)
    }
}

pub fn annotated_path(dest: &std::path::Path) -> PathBuf {
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    dest.with_file_name(format!("{stem}.annotated.png"))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<CaptureInfo>,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<Bounds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<Bounds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotated: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_id: Option<i32>,
    pub source: String,
    pub system_recording_indicator: bool,
    pub coordinate_space: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

impl Shot {
    pub fn at(path: PathBuf) -> Self {
        Shot {
            capture: None,
            path,
            scale: None,
            window: None,
            window_id: None,
            region: None,
            annotated: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CleanupRequest {
    pub session: SessionContext,
    pub state: Value,
}

/// `resume`: end a pause the adapter took because a person used the target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResumeRequest {
    pub session: SessionContext,
    pub state: Value,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CleanupOutcome {
    /// Human-readable list of released resources.
    #[serde(default)]
    pub released: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restored: Vec<Value>,
}

/// One tab or popup that belongs to the session's own target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabInfo {
    /// `t1` is the tab `prepare` opened or attached to; later ones are
    /// numbered in the order they were found. Numbers are never reused.
    pub tab: String,
    /// Without query, fragment and user info: popups often carry tokens there.
    pub url: String,
    pub title: String,
    /// The tab that opened this one; `None` for `t1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opener: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabRequest {
    pub session: SessionContext,
    pub state: Value,
    /// Tab to work on from now on; `None` only lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch: Option<String>,
    pub focus_policy: FocusPolicy,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabReport {
    pub tabs: Vec<TabInfo>,
    /// The tab later calls work on.
    pub active: String,
    /// The browser was told to show that tab.
    #[serde(default)]
    pub activated: bool,
}

/// The contract every adapter implements.
///
/// Adapters return failures as they are. An adapter must never fall back from
/// a failed semantic action to global input on its own; the core rejects
/// outcomes whose input class is more invasive than the declared capability.
#[async_trait]
pub trait Adapter: Send + Sync {
    fn describe(&self) -> AdapterInfo;
    async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome>;
    async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot>;
    async fn act(&self, req: ActRequest) -> Result<ActOutcome>;
    async fn screenshot(&self, req: ShotRequest) -> Result<Shot>;
    async fn cleanup(&self, req: CleanupRequest) -> Result<CleanupOutcome>;

    async fn recording_source(
        &self,
        _fps: u32,
        _allow_system_capture: bool,
    ) -> Result<std::sync::Arc<dyn RecordingSource>> {
        Err(Error::new(
            ErrorCode::Unsupported,
            "this adapter has no target-only recording source",
        ))
    }

    async fn window(&self, _req: WindowRequest) -> Result<Option<Bounds>> {
        Ok(None)
    }

    /// Called after `wait_for_app` confirms the target window is ready, so an
    /// adapter that attached while the app was still starting can finalize its
    /// toolkit profile and window-dependent setup (such as accessibility
    /// attributes). `Ok(None)` keeps the outcome returned by `prepare`.
    async fn finish_prepare(&self, _req: WindowRequest) -> Result<Option<PrepareOutcome>> {
        Ok(None)
    }

    /// Lists the tabs and popups of the session's target and, when asked,
    /// makes one of them the target of later calls. Never switches by itself.
    async fn tabs(&self, _req: TabRequest) -> Result<TabReport> {
        Err(Error::new(
            ErrorCode::Unsupported,
            "this adapter's sessions have one target; it has no tabs",
        )
        .with_details(serde_json::json!({"reason": "tabs_unsupported"})))
    }

    /// The process this session started whose native windows another session
    /// may drive. It must still be running and belong to this session: an
    /// attached or connected target is the user's and is never handed over.
    async fn native_process(&self) -> Result<u32> {
        Err(Error::new(
            ErrorCode::Unsupported,
            "this session has no process of its own with native windows",
        )
        .with_details(serde_json::json!({"reason": "no_owned_native_process"})))
    }

    /// The process this session only attached to, if it may leave a state in
    /// it that has to be undone when the daemon dies without cleaning up. The
    /// daemon records it like [`PrepareOutcome::owned`] but never ends it.
    async fn attached_process(&self) -> Option<u32> {
        None
    }

    fn routes_shot_points_by_window_id(&self) -> bool {
        false
    }

    /// Ends a pause the adapter took because a person used the target app
    /// (input stays refused from the person's input until a snapshot that
    /// started after it and this call). `None`: the adapter never pauses.
    async fn resume(&self, _req: ResumeRequest) -> Result<Option<Value>> {
        Ok(None)
    }

    /// Sends the entries of a batch in order, with nothing between them but
    /// the requested pauses (see [`crate::batch`]). Every target is already
    /// resolved; an entry that fails stops the rest.
    async fn act_batch(
        &self,
        _req: crate::batch::ActBatchRequest,
    ) -> Result<crate::batch::ActBatchOutcome> {
        Err(Error::new(
            ErrorCode::Unsupported,
            "this adapter cannot send several inputs as one action",
        )
        .with_details(serde_json::json!({"reason": "batch_unsupported"}))
        .before_dispatch())
    }

    /// A cheap reading of the act target and its window, compared before and
    /// after an action to tell `changed` from `no_change`. It must not take a
    /// snapshot generation, move or activate anything. `None`: not available.
    async fn fingerprint(&self, _req: FingerprintRequest) -> Result<Option<Value>> {
        Ok(None)
    }

    fn identity_pattern(&self, target: &Value) -> IdentityPattern {
        IdentityPattern::from_target(target)
    }

    fn diagnose(&self, value: &Value, _session: &SessionId) -> Vec<Diagnostic> {
        serde_json::from_value(value["diagnostics"].clone()).unwrap_or_default()
    }

    fn take_diagnostics(&self) -> Option<Value> {
        None
    }
}

pub struct RecordingFrame {
    pub png: Vec<u8>,
    pub sequence: u64,
    pub age_ms: u64,
    pub status: String,
    pub geometry: Option<Bounds>,
    pub scale: Option<f64>,
    pub occlusion: Option<RecordingOcclusion>,
    /// For a fully covered window: the app's frame that shows it still draws.
    pub drawn_frame: Option<u64>,
    pub received_mono_ms: Option<u64>,
    pub captured_mono_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct RecordingOcclusion {
    pub possible: bool,
    pub overlapping_windows: usize,
    pub covering_windows: usize,
    pub fully_covered: bool,
}

pub fn monotonic_ms() -> u64 {
    static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    ORIGIN
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
}

pub fn capture_time_lower_bound(
    captured_seconds: f64,
    source_now_seconds: f64,
    mono_before_ms: u64,
) -> Option<u64> {
    if !captured_seconds.is_finite()
        || !source_now_seconds.is_finite()
        || captured_seconds < 0.0
        || source_now_seconds < captured_seconds
    {
        return None;
    }
    let age = ((source_now_seconds - captured_seconds) * 1000.0).ceil();
    if age > u64::MAX as f64 {
        return None;
    }
    Some(mono_before_ms.saturating_sub(age as u64))
}

#[async_trait]
pub trait RecordingSource: Send + Sync {
    async fn frame(&self) -> Result<RecordingFrame>;
    async fn close(&self) -> Result<()>;
    fn set_protected(&self, _protected: bool) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_timestamp_remains_before_a_mask_boundary_despite_late_delivery() {
        let captured = capture_time_lower_bound(10.0, 10.8, 1800).unwrap();
        assert!((998..=1000).contains(&captured));
        assert!(captured < 1200);
        assert_eq!(capture_time_lower_bound(f64::NAN, 10.8, 1800), None);
        assert_eq!(capture_time_lower_bound(11.0, 10.8, 1800), None);
    }

    #[test]
    fn a_human_request_is_judged_by_the_human_route_and_partial_actions_run() {
        let mut caps = table();
        caps.actions.insert(
            ActionOp::Press,
            ActionCapability {
                human: Some(InputClass::TargetedInput),
                ..capability(InputClass::Semantic, false)
            },
        );
        caps.actions.insert(
            ActionOp::Hover,
            ActionCapability {
                support: Support::Partial,
                ..capability(InputClass::TargetedInput, false)
            },
        );
        let human = check_action(
            &caps,
            ActionOp::Press,
            FocusPolicy::Strict,
            InputMode::Human,
        );
        assert_eq!(human.unwrap().input_class, InputClass::TargetedInput);
        let semantic = check_action(
            &caps,
            ActionOp::Press,
            FocusPolicy::Strict,
            InputMode::Semantic,
        );
        assert_eq!(semantic.unwrap().input_class, InputClass::Semantic);
        let without = check_action(
            &caps,
            ActionOp::TypeText,
            FocusPolicy::Strict,
            InputMode::Human,
        );
        assert_eq!(without.unwrap().input_class, InputClass::TargetedInput);
        assert!(
            check_action(
                &caps,
                ActionOp::Hover,
                FocusPolicy::Strict,
                InputMode::Human
            )
            .is_ok()
        );
        assert_eq!(InputMode::parse("human").unwrap(), InputMode::Human);
        assert!(InputMode::parse("mouse").is_err());
    }

    fn capability(input_class: InputClass, needs_foreground: bool) -> ActionCapability {
        ActionCapability {
            support: Support::Supported,
            input_class,
            needs_foreground,
            point: false,
            human: None,
        }
    }

    fn table() -> Capabilities {
        let mut actions = BTreeMap::new();
        actions.insert(ActionOp::Press, capability(InputClass::Semantic, false));
        actions.insert(
            ActionOp::TypeText,
            capability(InputClass::TargetedInput, false),
        );
        actions.insert(ActionOp::Key, capability(InputClass::GlobalInput, false));
        actions.insert(ActionOp::Click, capability(InputClass::TargetedInput, true));
        actions.insert(
            ActionOp::Select,
            ActionCapability {
                support: Support::PermissionDenied,
                input_class: InputClass::Semantic,
                needs_foreground: false,
                point: false,
                human: None,
            },
        );
        actions.insert(
            ActionOp::Toggle,
            ActionCapability {
                support: Support::Unsupported,
                input_class: InputClass::Semantic,
                needs_foreground: false,
                point: false,
                human: None,
            },
        );
        Capabilities {
            snapshot: Support::Supported,
            screenshot: Support::Supported,
            actions,
            permission_details: BTreeMap::new(),
            unsupported_details: BTreeMap::new(),
            partial_details: BTreeMap::new(),
            default_input: InputMode::Semantic,
            batch: Support::Unsupported,
        }
    }

    #[test]
    fn the_annotated_shot_sits_next_to_the_original() {
        assert_eq!(
            annotated_path(std::path::Path::new("/e/shots/0003.png")),
            PathBuf::from("/e/shots/0003.annotated.png")
        );
    }

    #[test]
    fn permission_refusals_carry_the_adapters_details() {
        let mut caps = table();
        let generic = check_action(
            &caps,
            ActionOp::Select,
            FocusPolicy::Strict,
            InputMode::Semantic,
        )
        .unwrap_err();
        assert_eq!(generic.code, ErrorCode::PermissionDenied);
        assert!(
            generic.details.get("permission").is_none(),
            "{:?}",
            generic.details
        );
        caps.permission_details.insert(
            "select".into(),
            PermissionDetail {
                message: "turn on Example in Settings".into(),
                details: serde_json::json!({"permission": "example", "settings": "Settings > Example"}),
            },
        );
        let error = check_action(
            &caps,
            ActionOp::Select,
            FocusPolicy::Strict,
            InputMode::Semantic,
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::PermissionDenied);
        assert_eq!(error.message, "turn on Example in Settings");
        assert_eq!(error.details["permission"], "example");
        let screenshot = caps.permission_denied("screenshot", "generic".into());
        assert_eq!(screenshot.message, "generic", "no detail for this entry");
        // Round trip, and an empty map is left out.
        let text = serde_json::to_value(&caps).unwrap();
        assert_eq!(
            text["permission_details"]["select"]["details"]["permission"],
            "example"
        );
        assert_eq!(serde_json::from_value::<Capabilities>(text).unwrap(), caps);
        assert!(
            serde_json::to_value(table())
                .unwrap()
                .get("permission_details")
                .is_none()
        );
    }

    #[test]
    fn strict_policy_allows_semantic_and_targeted_input() {
        let caps = table();
        assert!(
            check_action(
                &caps,
                ActionOp::Press,
                FocusPolicy::Strict,
                InputMode::Semantic
            )
            .is_ok()
        );
        assert!(
            check_action(
                &caps,
                ActionOp::TypeText,
                FocusPolicy::Strict,
                InputMode::Semantic
            )
            .is_ok()
        );
    }

    #[test]
    fn strict_policy_rejects_global_input_and_foreground() {
        let caps = table();
        for op in [ActionOp::Key, ActionOp::Click] {
            let error =
                check_action(&caps, op, FocusPolicy::Strict, InputMode::Semantic).unwrap_err();
            assert_eq!(error.code, ErrorCode::FocusRequired, "{op:?}");
            assert!(
                check_action(&caps, op, FocusPolicy::AllowForeground, InputMode::Semantic).is_ok()
            );
        }
    }

    #[test]
    fn unsupported_and_permission_denied_are_distinct() {
        let caps = table();
        let policy = FocusPolicy::AllowForeground;
        assert_eq!(
            check_action(&caps, ActionOp::Select, policy, InputMode::Semantic)
                .unwrap_err()
                .code,
            ErrorCode::PermissionDenied
        );
        assert_eq!(
            check_action(&caps, ActionOp::Toggle, policy, InputMode::Semantic)
                .unwrap_err()
                .code,
            ErrorCode::Unsupported
        );
        assert_eq!(
            check_action(&caps, ActionOp::Focus, policy, InputMode::Semantic)
                .unwrap_err()
                .code,
            ErrorCode::Unsupported
        );
    }

    fn outcome(input_class: InputClass, foreground_switched: bool) -> ActOutcome {
        ActOutcome {
            input_class,
            foreground_switched,
            focus_change_observed: None,
            detail: Value::Null,
            state: None,
            verification: None,
            input_path: None,
            fallback_reason: None,
        }
    }

    #[test]
    fn outcome_may_not_escalate_input_class() {
        let declared = capability(InputClass::Semantic, false);
        assert!(
            check_outcome(
                &declared,
                FocusPolicy::Strict,
                &outcome(InputClass::Semantic, false)
            )
            .is_ok()
        );
        let error = check_outcome(
            &declared,
            FocusPolicy::AllowForeground,
            &outcome(InputClass::GlobalInput, false),
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::AdapterFailed);
    }

    #[test]
    fn outcome_may_not_switch_foreground_under_strict_policy() {
        let declared = capability(InputClass::Semantic, false);
        let mut switched = outcome(InputClass::Semantic, true);
        switched.detail =
            serde_json::json!({"foreground": {"before": {"pid": 7}, "after": {"pid": 9}}});
        let error = check_outcome(&declared, FocusPolicy::Strict, &switched).unwrap_err();
        assert_eq!(error.code, ErrorCode::AdapterFailed);
        assert_eq!(error.details["reason"], "foreground_switched");
        // The adapter's account of the switch is kept.
        assert_eq!(error.details["detail"], switched.detail);
        assert!(check_outcome(&declared, FocusPolicy::AllowForeground, &switched).is_ok());
    }

    #[test]
    fn wire_names_are_stable() {
        assert_eq!(
            serde_json::to_value(InputClass::TargetedInput).unwrap(),
            "targeted-input"
        );
        assert_eq!(
            serde_json::to_value(InputClass::GlobalInput).unwrap(),
            "global-input"
        );
        assert_eq!(
            serde_json::to_value(Support::PermissionDenied).unwrap(),
            "permission_denied"
        );
        for op in ActionOp::ALL {
            assert_eq!(serde_json::to_value(op).unwrap(), op.as_str());
            assert_eq!(ActionOp::parse(op.as_str()).unwrap(), op);
        }
        assert_eq!(
            ActionOp::parse("tap").unwrap_err().code,
            ErrorCode::InvalidArgs
        );
    }

    fn leaf(element: u32) -> Node {
        Node {
            element,
            role: "button".into(),
            name: None,
            value: None,
            states: vec![],
            children: vec![],
            ..Node::default()
        }
    }

    #[test]
    fn platform_identifiers_pass_through_to_agents() {
        let plain: Node = serde_json::from_value(serde_json::json!({
            "element": 1, "role": "button"
        }))
        .unwrap();
        assert_eq!(plain.platform, None);
        assert!(plain.to_ref_value(3).get("platform").is_none());
        assert!(
            serde_json::to_value(&plain)
                .unwrap()
                .get("platform")
                .is_none()
        );

        let mut node = leaf(2);
        node.platform = Some(serde_json::json!({"automation_id": "addButton"}));
        let shown = node.to_ref_value(3);
        assert_eq!(shown["ref"], "@3:e2");
        assert_eq!(shown["platform"]["automation_id"], "addButton");
        let back: Node = serde_json::from_value(serde_json::to_value(&node).unwrap()).unwrap();
        assert_eq!(back, node);
    }

    #[test]
    fn limited_tree_respects_depth_and_node_budget() {
        let mut middle = leaf(2);
        middle.children = vec![leaf(3), leaf(4)];
        let mut root = leaf(1);
        root.children = vec![middle, leaf(5)];
        assert_eq!(root.count(), 5);

        let (all, cut) = root.limited(None, None);
        assert_eq!((all.count(), cut), (5, false));

        let (shallow, cut) = root.limited(None, Some(1));
        assert_eq!((shallow.count(), cut), (3, true));

        let (few, cut) = root.limited(Some(3), None);
        assert_eq!((few.count(), cut), (3, true));
        let mut order = vec![];
        few.walk(&mut |n| order.push(n.element));
        assert_eq!(order, vec![1, 2, 3]);
    }

    #[test]
    fn detects_duplicate_elements() {
        let mut root = leaf(1);
        root.children = vec![leaf(2), leaf(2)];
        assert_eq!(root.duplicate_element(), Some(2));
        root.children.pop();
        assert_eq!(root.duplicate_element(), None);
    }

    #[test]
    fn v2_node_fields_are_optional_and_reach_agents() {
        let plain: Node =
            serde_json::from_value(serde_json::json!({"element": 1, "role": "button"})).unwrap();
        assert_eq!(plain.bounds, None);
        assert!(plain.actions.is_empty());
        let wire = serde_json::to_value(&plain).unwrap();
        for key in ["bounds", "actions", "region"] {
            assert!(wire.get(key).is_none(), "{key}");
        }
        let mut node = leaf(2);
        node.bounds = Some(Bounds {
            x: 10.0,
            y: 20.0,
            w: 30.0,
            h: 40.0,
        });
        node.actions = vec!["press".into()];
        node.region = Some(Region::Menubar);
        let shown = node.to_ref_value(4);
        assert_eq!(shown["bounds"]["w"], 30.0);
        assert_eq!(shown["actions"][0], "press");
        assert_eq!(shown["region"], "menubar");
        let back: Node = serde_json::from_value(serde_json::to_value(&node).unwrap()).unwrap();
        assert_eq!(back, node);
    }

    #[test]
    fn regions_are_inherited_when_counting() {
        let mut menubar = leaf(2);
        menubar.region = Some(Region::Menubar);
        menubar.children = vec![leaf(3), leaf(4)];
        let mut root = leaf(1);
        root.children = vec![menubar, leaf(5)];
        let counts = root.region_counts();
        assert_eq!((counts.content_nodes, counts.menubar_nodes), (2, 3));
    }

    #[test]
    fn act_requests_keep_the_v1_element_field() {
        let request = ActRequest {
            session: SessionContext {
                id: SessionId::parse("s").unwrap(),
                feature_id: None,
                scene_id: None,
            },
            state: Value::Null,
            generation: 3,
            target: ActTarget::Element { element: 7 },
            op: ActionOp::Press,
            value: None,
            focus_policy: FocusPolicy::Strict,
            to: None,
            scroll: None,
            input: InputMode::Semantic,
            fallback: true,
            observe_effect: true,
        };
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["element"], 7);
        assert!(wire.get("point").is_none() && wire.get("to").is_none());
        assert_eq!(serde_json::from_value::<ActRequest>(wire).unwrap(), request);
        let mut point = request.clone();
        point.target = ActTarget::Point {
            point: ShotPointTarget {
                x: 5.0,
                y: 6.0,
                window: Bounds::default(),
                window_id: None,
            },
        };
        point.op = ActionOp::Scroll;
        point.scroll = Some(ScrollBy::Delta { dx: 0.0, dy: -40.0 });
        let wire = serde_json::to_value(&point).unwrap();
        assert!(wire.get("element").is_none());
        assert_eq!(wire["point"]["x"], 5.0);
        assert_eq!(wire["scroll"]["delta"]["dy"], -40.0);
        assert_eq!(serde_json::from_value::<ActRequest>(wire).unwrap(), point);
        assert_eq!(point.element().unwrap_err().code, ErrorCode::Unsupported);
    }

    #[test]
    fn point_targets_need_a_v2_adapter_that_declares_them() {
        let mut click = capability(InputClass::TargetedInput, false);
        assert!(check_point(&click, ActionOp::Click, 2).is_err());
        click.point = true;
        assert!(check_point(&click, ActionOp::Click, 2).is_ok());
        assert!(check_point(&click, ActionOp::Click, 1).is_err());
        assert!(check_point(&click, ActionOp::Press, 2).is_err());
    }

    /// Harm if it fails: a caller that sent `--at` to an action without a
    /// point gets no list of actions that take one and retries the same
    /// refused request.
    #[test]
    fn point_target_refusals_name_the_point_ops_and_the_next_step() {
        let mut click = capability(InputClass::TargetedInput, false);
        for (op, point) in [(ActionOp::TypeText, true), (ActionOp::Click, false)] {
            click.point = point;
            let error = check_point(&click, op, 2).unwrap_err();
            assert_eq!(error.code, ErrorCode::Unsupported);
            assert_eq!(error.details["reason"], "point_target_unsupported");
            assert_eq!(error.details["op"], op.as_str());
            assert_eq!(
                error.details["point_ops"],
                serde_json::json!([
                    "click",
                    "hover",
                    "double-click",
                    "right-click",
                    "drag",
                    "scroll"
                ])
            );
            assert!(
                error.details["hint"]
                    .as_str()
                    .is_some_and(|hint| hint.contains("--ref")),
                "{error:?}"
            );
        }
    }

    #[test]
    fn unsupported_entries_may_explain_why() {
        let mut caps = table();
        caps.unsupported_details.insert(
            "toggle".into(),
            PermissionDetail {
                message: "toggle cannot run in the background".into(),
                details: serde_json::json!({"reason": "background"}),
            },
        );
        let error = check_action(
            &caps,
            ActionOp::Toggle,
            FocusPolicy::AllowForeground,
            InputMode::Semantic,
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);
        assert_eq!(error.details["reason"], "background");
    }

    #[test]
    fn verification_prefers_the_adapters_verdict_then_observation() {
        let unknown = Verification::combine(None, None, None);
        assert_eq!(unknown.verdict, Verdict::Unknown);
        let unchanged = Verification::combine(None, Some(false), None);
        assert_eq!(unchanged.verdict, Verdict::Unchanged);
        let changed = Verification::combine(None, Some(true), None);
        assert_eq!(changed.verdict, Verdict::Unknown);
        assert!(changed.basis.is_empty());
        assert_eq!(changed.tree_changed, Some(true));
        let changed_read_back = Verification::combine(
            Some(Verification::verified("value_read_back")),
            Some(true),
            None,
        );
        assert_eq!(changed_read_back.verdict, Verdict::Verified);
        assert_eq!(changed_read_back.basis, ["value_read_back"]);
        let unmet = Verification::combine(None, Some(true), Some(false));
        assert_eq!(unmet.verdict, Verdict::NotMet);
        assert_eq!(unmet.basis, ["expect_not_met"]);
        let unmet_read_back = Verification::combine(
            Some(Verification::verified("value_read_back")),
            None,
            Some(false),
        );
        assert_eq!(unmet_read_back.verdict, Verdict::NotMet);
        let met = Verification::combine(None, Some(false), Some(true));
        assert_eq!(met.verdict, Verdict::Verified);
        assert_eq!(met.basis, ["expect_met"]);
        let adapter = Verification::combine(
            Some(Verification::verified("value_read_back")),
            Some(false),
            None,
        );
        assert_eq!(adapter.verdict, Verdict::Verified);
        assert_eq!(adapter.tree_changed, Some(false));
    }

    #[test]
    fn effects_are_reported_apart_from_the_verdict() {
        let stale =
            Verification::unknown().with_effect(Effect::NoChange, vec!["tree".into()], true);
        assert_eq!(stale.effect, Some(Effect::Unknown));
        assert_eq!(stale.effect_basis, ["tree", "observation_stale"]);
        let changed = Verification::unknown().with_effect(Effect::Changed, vec![], true);
        assert_eq!(changed.effect, Some(Effect::Changed));
        assert_eq!(changed.verdict, Verdict::Unknown);
        let encoded = serde_json::to_value(&changed).unwrap();
        assert_eq!(encoded["effect"], "changed");
        assert_eq!(
            serde_json::to_value(Effect::NoChange).unwrap(),
            serde_json::json!("no_change")
        );
        assert_eq!(
            serde_json::to_value(Verdict::NotMet).unwrap(),
            serde_json::json!("not_met")
        );
        assert_eq!(effect_of_tree(Some(false)).0, Effect::NoChange);
        assert_eq!(effect_of_tree(None).0, Effect::Unknown);
    }

    #[test]
    fn fingerprints_compare_part_by_part() {
        use serde_json::json;
        let before = json!({"window": {"digest": "a"}, "element": {"digest": "x"}});
        let same = json!({"window": {"digest": "a"}, "element": {"digest": "x"}});
        assert_eq!(fingerprint_changes(&before, &same), Some(vec![]));
        let moved = json!({"window": {"digest": "b"}, "element": {"digest": "x"}});
        assert_eq!(
            fingerprint_changes(&before, &moved),
            Some(vec!["window".to_owned()])
        );
        let partial =
            json!({"window": {"digest": "b", "comparable": false}, "element": {"digest": "y"}});
        assert_eq!(
            fingerprint_changes(&before, &partial),
            Some(vec!["element".to_owned()])
        );
        let nothing = json!({"window": {"comparable": false}});
        assert_eq!(fingerprint_changes(&before, &nothing), None);
        assert_eq!(fingerprint_changes(&json!(null), &before), None);
    }
}
