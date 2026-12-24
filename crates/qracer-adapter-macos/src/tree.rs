//! Turning AX attribute values into qracer nodes, and the limits of one
//! snapshot walk. Pure data: the AX calls that fill [`AxAttrs`] live in the
//! macOS-only part of the crate.

use std::time::{Duration, Instant};

use qracer_core::adapter::{ActionOp, Bounds, Node, Region, Scope};
use serde_json::{Map, Value};

/// An attribute value as read from AX, reduced to what a node needs.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum AxValue {
    #[default]
    None,
    Text(String),
    Number(f64),
    Bool(bool),
    /// A value of another type (point, element, array, ...), by type name.
    Other(String),
}

/// The attributes of one AX element that a node is made from.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AxAttrs {
    pub role: Option<String>,
    pub subrole: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub placeholder: Option<String>,
    pub identifier: Option<String>,
    pub value: AxValue,
    pub enabled: Option<bool>,
    pub focused: Option<bool>,
    pub selected: Option<bool>,
    pub expanded: Option<bool>,
    pub minimized: Option<bool>,
    pub modal: Option<bool>,
    pub position: Option<(f64, f64)>,
    pub size: Option<(f64, f64)>,
    pub actions: Vec<String>,
    pub role_description: Option<String>,
    pub help: Option<String>,
    pub dom_identifier: Option<String>,
}

/// An element walked from AX, numbered in walk order (pre-order).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RawNode {
    pub element: u32,
    pub attrs: AxAttrs,
    pub children: Vec<RawNode>,
}

/// Whether the walked tree shows nothing inside the app's windows: no
/// window at all, or windows without an operable element or a text leaf
/// (title-bar buttons do not count, and neither does a container that has
/// only a name). Chromium, Electron and Flutter apps show such a shell
/// until their accessibility is switched on. `root` is the app, or the
/// selected window itself.
pub fn window_content_is_empty(root: &RawNode) -> bool {
    windows(root).iter().all(|window| {
        !window
            .children
            .iter()
            .any(|child| !is_title_label(window, child) && is_content(child))
    })
}

fn is_title_label(window: &RawNode, child: &RawNode) -> bool {
    let title = window.attrs.title.as_deref().filter(|t| !t.is_empty());
    child.attrs.role.as_deref() == Some("AXStaticText")
        && child.children.is_empty()
        && title.is_some_and(|title| {
            child.attrs.title.as_deref() == Some(title)
                || matches!(&child.attrs.value, AxValue::Text(t) if t == title)
        })
}

fn windows(root: &RawNode) -> Vec<&RawNode> {
    fn is_window(node: &RawNode) -> bool {
        node.attrs.role.as_deref() == Some("AXWindow")
    }
    if is_window(root) {
        vec![root]
    } else {
        root.children.iter().filter(|n| is_window(n)).collect()
    }
}

pub fn node_count(root: &RawNode) -> usize {
    1 + root.children.iter().map(node_count).sum::<usize>()
}

pub fn collapse(root: &RawNode) -> Option<&'static str> {
    windows(root).into_iter().find_map(window_collapse)
}

fn window_collapse(window: &RawNode) -> Option<&'static str> {
    let (_, _, width, height) = frame(&window.attrs)?;
    if width < 1.0 || height < 1.0 {
        return None;
    }
    let mut meaningful = Vec::new();
    let mut oversized = false;
    let mut stack: Vec<&RawNode> = window
        .children
        .iter()
        .filter(|child| !is_title_label(window, child))
        .collect();
    while let Some(node) = stack.pop() {
        if is_chrome(node) {
            continue;
        }
        if frame(&node.attrs).is_some_and(|(_, _, w, h)| w > width * 1.5 && h > height * 1.5) {
            oversized = true;
        }
        if is_operable(&node.attrs) || is_text_leaf(node) {
            meaningful.push(node);
        }
        stack.extend(node.children.iter());
    }
    if oversized {
        return Some("bounds_exceed_window");
    }
    match meaningful.as_slice() {
        [only]
            if is_operable(&only.attrs)
                && frame(&only.attrs)
                    .is_some_and(|(_, _, w, h)| w >= width * 0.9 && h >= height * 0.8) =>
        {
            Some("window_wide_press_group")
        }
        _ => None,
    }
}

fn frame(attrs: &AxAttrs) -> Option<(f64, f64, f64, f64)> {
    let (x, y) = attrs.position?;
    let (w, h) = attrs.size?;
    Some((x, y, w, h))
}

const OPERABLE_ROLES: [&str; 15] = [
    "AXButton",
    "AXCheckBox",
    "AXRadioButton",
    "AXTextField",
    "AXTextArea",
    "AXSlider",
    "AXPopUpButton",
    "AXComboBox",
    "AXMenuButton",
    "AXLink",
    "AXIncrementor",
    "AXStepper",
    "AXDisclosureTriangle",
    "AXColorWell",
    "AXDateField",
];

const OPERATING_ACTIONS: [&str; 5] = [
    "AXPress",
    "AXIncrement",
    "AXDecrement",
    "AXConfirm",
    "AXPick",
];

const CONTAINER_ROLES: [&str; 7] = [
    "AXGroup",
    "AXUnknown",
    "AXSplitGroup",
    "AXScrollArea",
    "AXLayoutArea",
    "AXLayoutItem",
    "AXImage",
];

pub fn is_container(role: Option<&str>) -> bool {
    role.is_none_or(|r| CONTAINER_ROLES.contains(&r))
}

pub fn is_operable(attrs: &AxAttrs) -> bool {
    attrs
        .role
        .as_deref()
        .is_some_and(|r| OPERABLE_ROLES.contains(&r))
        || attrs
            .actions
            .iter()
            .any(|a| OPERATING_ACTIONS.contains(&a.as_str()))
}

fn is_chrome(node: &RawNode) -> bool {
    matches!(
        node.attrs.subrole.as_deref(),
        Some("AXCloseButton" | "AXMinimizeButton" | "AXZoomButton" | "AXFullScreenButton")
    )
}

fn is_text_leaf(node: &RawNode) -> bool {
    let has_text = [&node.attrs.title, &node.attrs.description]
        .into_iter()
        .any(|t| t.as_deref().is_some_and(|t| !t.trim().is_empty()))
        || matches!(&node.attrs.value, AxValue::Text(t) if !t.trim().is_empty())
        || matches!(node.attrs.value, AxValue::Number(_) | AxValue::Bool(_));
    node.children.is_empty() && has_text && !is_container(node.attrs.role.as_deref())
}

fn is_content(node: &RawNode) -> bool {
    if is_chrome(node) {
        return false;
    }
    is_operable(&node.attrs) || is_text_leaf(node) || node.children.iter().any(is_content)
}

/// qracer role for an AX role and subrole. Unknown roles lose their `AX`
/// prefix and are lowercased.
pub fn role_name(role: Option<&str>, subrole: Option<&str>) -> String {
    let Some(role) = role else {
        return "unknown".to_owned();
    };
    let by_subrole = match subrole {
        Some("AXDialog" | "AXSystemDialog" | "AXFloatingWindow") if role == "AXWindow" => {
            Some(if subrole == Some("AXFloatingWindow") {
                "window"
            } else {
                "dialog"
            })
        }
        Some("AXSearchField") => Some("searchbox"),
        Some("AXSwitch") => Some("switch"),
        Some("AXTabButton") => Some("tab"),
        Some("AXSortButton") => Some("button"),
        _ => None,
    };
    if let Some(name) = by_subrole {
        return name.to_owned();
    }
    let name = match role {
        "AXApplication" => "application",
        "AXWindow" => "window",
        "AXSheet" | "AXDrawer" => "dialog",
        "AXButton" | "AXMenuButton" | "AXDisclosureTriangle" => "button",
        "AXCheckBox" => "checkbox",
        "AXRadioButton" => "radio",
        "AXRadioGroup" => "radiogroup",
        "AXTextField" | "AXTextArea" => "textbox",
        "AXStaticText" => "text",
        "AXSlider" => "slider",
        "AXIncrementor" | "AXStepper" => "spinbutton",
        "AXPopUpButton" | "AXComboBox" => "combobox",
        "AXMenuBar" => "menubar",
        "AXMenuBarItem" | "AXMenuItem" => "menuitem",
        "AXMenu" => "menu",
        "AXList" => "list",
        "AXTable" => "table",
        "AXOutline" | "AXBrowser" => "tree",
        "AXRow" => "row",
        "AXColumn" => "column",
        "AXCell" => "cell",
        "AXGroup" | "AXSplitGroup" | "AXLayoutArea" | "AXLayoutItem" => "group",
        "AXScrollArea" => "scrollarea",
        "AXScrollBar" => "scrollbar",
        "AXImage" => "image",
        "AXLink" => "link",
        "AXTabGroup" => "tablist",
        "AXToolbar" => "toolbar",
        "AXSplitter" => "separator",
        "AXProgressIndicator" | "AXBusyIndicator" | "AXLevelIndicator" => "progressbar",
        "AXHeading" => "heading",
        "AXWebArea" => "document",
        "AXColorWell" => "colorwell",
        "AXDateField" => "datefield",
        "AXValueIndicator" => "thumb",
        other => {
            return other
                .strip_prefix("AX")
                .unwrap_or(other)
                .to_ascii_lowercase();
        }
    };
    name.to_owned()
}

fn non_empty(text: &Option<String>) -> Option<String> {
    text.as_ref()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

fn number_text(number: f64) -> String {
    if number.fract() == 0.0 && number.abs() < 1e15 {
        format!("{}", number as i64)
    } else {
        format!("{number}")
    }
}

/// Roles whose numeric value is a check state (0 off, 1 on, 2 mixed).
fn is_checkable(role: &str) -> bool {
    matches!(role, "checkbox" | "radio" | "switch")
}

/// A password field (`NSSecureTextField` reports the subrole, some
/// controls the role).
fn is_secure(attrs: &AxAttrs) -> bool {
    [attrs.role.as_deref(), attrs.subrole.as_deref()].contains(&Some("AXSecureTextField"))
}

/// One node without children.
pub fn node_of(element: u32, attrs: &AxAttrs) -> Node {
    let role = role_name(attrs.role.as_deref(), attrs.subrole.as_deref());
    let name = non_empty(&attrs.title).or_else(|| non_empty(&attrs.description));
    let mut states = Vec::new();
    if attrs.enabled == Some(false) {
        states.push("disabled".to_owned());
    }
    if attrs.focused == Some(true) {
        states.push("focused".to_owned());
    }
    if attrs.selected == Some(true) {
        states.push("selected".to_owned());
    }
    let mut value = None;
    match (&attrs.value, is_checkable(&role)) {
        (AxValue::Number(n), true) => match *n as i64 {
            1 => states.push("checked".to_owned()),
            2 => states.push("mixed".to_owned()),
            _ => {}
        },
        (AxValue::Bool(true), true) => states.push("checked".to_owned()),
        (AxValue::Text(text), _) => value = Some(text.clone()),
        (AxValue::Number(n), false) => value = Some(number_text(*n)),
        _ => {}
    }
    match attrs.expanded {
        Some(true) => states.push("expanded".to_owned()),
        Some(false) => states.push("collapsed".to_owned()),
        None => {}
    }
    if attrs.minimized == Some(true) {
        states.push("minimized".to_owned());
    }
    if attrs.modal == Some(true) {
        states.push("modal".to_owned());
    }
    if is_secure(attrs) {
        states.push(qracer_core::privacy::PROTECTED_STATE.to_owned());
    }
    let mut platform = Map::new();
    for (key, text) in [
        ("role_description", &attrs.role_description),
        ("help", &attrs.help),
        ("dom_id", &attrs.dom_identifier),
    ] {
        if let Some(text) = non_empty(text) {
            platform.insert(key.to_owned(), Value::String(text));
        }
    }
    Node {
        element,
        role,
        name,
        value,
        states,
        platform: (!platform.is_empty()).then_some(Value::Object(platform)),
        actions: attrs
            .actions
            .iter()
            .filter_map(|a| action_name(a))
            .map(str::to_owned)
            .collect(),
        region: (attrs.role.as_deref() == Some("AXMenuBar")).then_some(Region::Menubar),
        ..Node::default()
    }
}

pub fn action_name(ax: &str) -> Option<&'static str> {
    let op = match ax {
        "AXPress" => ActionOp::Press,
        "AXIncrement" => ActionOp::Increment,
        "AXDecrement" => ActionOp::Decrement,
        "AXShowMenu" => ActionOp::ShowMenu,
        "AXConfirm" => ActionOp::Confirm,
        "AXCancel" => ActionOp::Cancel,
        "AXScrollToVisible" => ActionOp::ScrollIntoView,
        _ => return None,
    };
    Some(op.as_str())
}

/// The node tree of a walked element tree.
pub fn convert(raw: &RawNode) -> Node {
    convert_in(raw, None)
}

/// Whether `group`, a child of `window`, is the one that fills the window
/// below its title bar: the group holding a Flutter view.
pub fn holds_flutter_view(window: Bounds, group: Bounds) -> bool {
    let top = group.y - window.y;
    (group.x - window.x).abs() <= 0.5
        && (group.w - window.w).abs() <= 0.5
        && (0.0..=128.0).contains(&top)
        && (top + group.h - window.h).abs() <= 0.5
}

/// Runs `apply` on every node that Flutter draws: those in the group that
/// fills the window below its title bar.
pub fn in_flutter_content(node: &mut Node, apply: &mut impl FnMut(&mut Node)) {
    fn inside(node: &mut Node, apply: &mut impl FnMut(&mut Node)) {
        if node.region == Some(Region::Menubar) {
            return;
        }
        apply(node);
        for child in &mut node.children {
            inside(child, apply);
        }
    }
    if node.region == Some(Region::Menubar) {
        return;
    }
    let window = (node.role == "window").then_some(node.bounds);
    for child in &mut node.children {
        match window {
            None => in_flutter_content(child, apply),
            Some(Some(window))
                if child.role == "group"
                    && child.bounds.is_some_and(|b| holds_flutter_view(window, b)) =>
            {
                inside(child, apply)
            }
            Some(_) => {}
        }
    }
}

pub fn without_unreliable_expanded(mut root: Node) -> Node {
    in_flutter_content(&mut root, &mut |node| {
        let is_expansion = |state: &str| matches!(state, "expanded" | "collapsed");
        if !node.states.iter().any(|state| is_expansion(state)) {
            return;
        }
        let expanded = node.states.iter().any(|state| state == "expanded");
        node.states.retain(|state| !is_expansion(state));
        let platform = node.platform.get_or_insert_with(|| serde_json::json!({}));
        platform["ax_expanded"] = Value::Bool(expanded);
        platform["expanded_state_reliable"] = Value::Bool(false);
    });
    root
}

fn convert_in(raw: &RawNode, origin: Option<(f64, f64)>) -> Node {
    let origin = match (raw.attrs.role.as_deref(), raw.attrs.position) {
        (Some("AXWindow"), Some(position)) => Some(position),
        _ => origin,
    };
    let mut node = node_of(raw.element, &raw.attrs);
    if let (Some((ox, oy)), Some((x, y)), Some((w, h))) =
        (origin, raw.attrs.position, raw.attrs.size)
    {
        node.bounds = Some(Bounds {
            x: x - ox,
            y: y - oy,
            w,
            h,
        });
    }
    node.children = raw.children.iter().map(|c| convert_in(c, origin)).collect();
    node
}

/// Why a walk left nodes out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cut {
    Nodes,
    Depth,
    Time,
}

impl Cut {
    pub fn reason(self) -> &'static str {
        match self {
            Cut::Nodes => "max_nodes",
            Cut::Depth => "max_depth",
            Cut::Time => "snapshot_timeout",
        }
    }
}

/// Node, depth and time limits of one snapshot walk.
#[derive(Debug, Clone)]
pub struct Budget {
    nodes_left: u32,
    max_depth: u32,
    deadline: Instant,
    cuts: Vec<Cut>,
}

impl Budget {
    pub fn new(max_nodes: u32, max_depth: u32, time: Duration) -> Budget {
        Budget {
            nodes_left: max_nodes,
            max_depth,
            deadline: Instant::now() + time,
            cuts: Vec::new(),
        }
    }

    fn cut(&mut self, cut: Cut) -> bool {
        if !self.cuts.contains(&cut) {
            self.cuts.push(cut);
        }
        false
    }

    /// Whether a node at `depth` (root 0) may be added.
    pub fn admit(&mut self, depth: u32) -> bool {
        if depth > self.max_depth {
            return self.cut(Cut::Depth);
        }
        if self.nodes_left == 0 {
            return self.cut(Cut::Nodes);
        }
        if Instant::now() >= self.deadline {
            return self.cut(Cut::Time);
        }
        self.nodes_left -= 1;
        true
    }

    pub fn out_of_time(&self) -> bool {
        self.cuts.contains(&Cut::Time)
    }

    /// The limits that left nodes out, in the order they were hit.
    pub fn cuts(&self) -> &[Cut] {
        &self.cuts
    }
}

#[derive(Debug, Clone, Default)]
pub struct NodeHistory {
    scope: Option<Scope>,
    counts: std::collections::VecDeque<usize>,
    view: Option<View>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct View {
    pub size: Option<(f64, f64)>,
    pub labels: std::collections::BTreeSet<String>,
}

pub fn view(root: &RawNode) -> View {
    let size = windows(root).first().and_then(|w| w.attrs.size);
    let mut labels = std::collections::BTreeSet::new();
    let mut stack: Vec<&RawNode> = vec![root];
    while let Some(node) = stack.pop() {
        if node.attrs.role.as_deref() != Some("AXWindow")
            && node.attrs.role.as_deref() != Some("AXApplication")
        {
            let a = &node.attrs;
            let text = match &a.value {
                AxValue::Text(text) => Some(text.as_str()),
                _ => None,
            };
            for label in [
                a.title.as_deref(),
                a.description.as_deref(),
                a.placeholder.as_deref(),
                text,
            ]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            {
                labels.insert(label.to_owned());
            }
        }
        stack.extend(node.children.iter());
    }
    View { size, labels }
}

pub const NEW_LABEL_PERCENT: usize = 20;

#[derive(Debug, Clone, PartialEq)]
pub struct Shrink {
    pub nodes: usize,
    pub window_size_changed: Option<bool>,
    pub size_before: Option<(f64, f64)>,
    pub size_after: Option<(f64, f64)>,
    pub labels: usize,
    pub new_labels: Option<usize>,
}

pub fn shrink(baseline: Option<usize>, before: Option<&View>, root: &RawNode) -> Option<Shrink> {
    let nodes = node_count(root);
    if !shrunk(baseline, nodes) {
        return None;
    }
    let now = view(root);
    let new_labels = before.map(|b| now.labels.difference(&b.labels).count());
    if new_labels.is_some_and(|n| n * 100 > now.labels.len() * NEW_LABEL_PERCENT) {
        return None;
    }
    let size_before = before.and_then(|b| b.size);
    Some(Shrink {
        nodes,
        window_size_changed: size_before
            .zip(now.size)
            .map(|(a, b)| (a.0 - b.0).abs() > 1.0 || (a.1 - b.1).abs() > 1.0),
        size_before,
        size_after: now.size,
        labels: now.labels.len(),
        new_labels,
    })
}

pub const HISTORY: usize = 5;
pub const SHRINK_FROM: usize = 30;
pub const SHRINK_KEEP_PERCENT: usize = 40;
pub const SHRUNK_KEEP_PERCENT: usize = 50;

/// 40-50% of the recent maximum: reported as `tree_shrunk`, apart from both
/// a collapse (below 40%) and an ordinary screen change.
pub fn shrunk(baseline: Option<usize>, count: usize) -> bool {
    baseline.is_some_and(|b| {
        b >= SHRINK_FROM
            && count * 100 > b * SHRINK_KEEP_PERCENT
            && count * 100 <= b * SHRUNK_KEEP_PERCENT
    })
}

impl NodeHistory {
    pub fn baseline(&self, scope: Scope) -> Option<usize> {
        if self.scope != Some(scope) {
            return None;
        }
        self.counts.iter().copied().max()
    }

    pub fn dropped(&self, scope: Scope, count: usize) -> Option<usize> {
        self.baseline(scope)
            .filter(|&b| b >= SHRINK_FROM && count * 100 <= b * SHRINK_KEEP_PERCENT)
    }

    pub fn record(&mut self, scope: Scope, count: usize) {
        if self.scope != Some(scope) {
            self.reset(scope, count);
            return;
        }
        if self.counts.len() == HISTORY {
            self.counts.pop_front();
        }
        self.counts.push_back(count);
    }

    pub fn reset(&mut self, scope: Scope, count: usize) {
        self.scope = Some(scope);
        self.counts.clear();
        self.counts.push_back(count);
        self.view = None;
    }

    pub fn observe(&mut self, root: &RawNode) {
        self.view = Some(view(root));
    }

    pub fn last_view(&self, scope: Scope) -> Option<&View> {
        self.view.as_ref().filter(|_| self.scope == Some(scope))
    }
}

pub fn digest(root: &RawNode) -> (usize, String) {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut count = 0usize;
    let mut stack = vec![(root, 0u32)];
    while let Some((node, depth)) = stack.pop() {
        count += 1;
        depth.hash(&mut hasher);
        node_digest(&node.attrs, &mut hasher);
        stack.extend(node.children.iter().rev().map(|c| (c, depth + 1)));
    }
    (count, format!("{:016x}", hasher.finish()))
}

pub fn attrs_digest(attrs: &AxAttrs) -> String {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    node_digest(attrs, &mut hasher);
    format!("{:016x}", hasher.finish())
}

fn node_digest(attrs: &AxAttrs, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    attrs.role.hash(hasher);
    attrs.subrole.hash(hasher);
    attrs.title.hash(hasher);
    attrs.description.hash(hasher);
    attrs.identifier.hash(hasher);
    match &attrs.value {
        AxValue::None => 0u8.hash(hasher),
        AxValue::Text(text) => (1u8, text).hash(hasher),
        AxValue::Number(n) => (2u8, n.to_bits()).hash(hasher),
        AxValue::Bool(b) => (3u8, b).hash(hasher),
        AxValue::Other(kind) => (4u8, kind).hash(hasher),
    }
    (
        attrs.enabled,
        attrs.focused,
        attrs.selected,
        attrs.expanded,
        attrs.minimized,
        attrs.modal,
    )
        .hash(hasher);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Harm if it fails: a window away from the screen's origin, as on a
    /// second display, never holds a Flutter view, so its elements keep the
    /// engine's frame for the drawn pointer.
    #[test]
    fn the_flutter_view_group_is_found_wherever_the_window_is() {
        let rect = |x, y, w, h| Bounds { x, y, w, h };
        let window = rect(2400.0, 500.0, 802.0, 632.0);
        assert!(holds_flutter_view(
            window,
            rect(2400.0, 532.0, 802.0, 600.0)
        ));
        assert!(holds_flutter_view(
            rect(0.0, 0.0, 802.0, 632.0),
            rect(0.0, 32.0, 802.0, 600.0)
        ));
        assert!(!holds_flutter_view(
            window,
            rect(2400.0, 532.0, 400.0, 600.0)
        ));
        assert!(!holds_flutter_view(
            window,
            rect(2400.0, 500.0, 802.0, 600.0)
        ));
    }

    #[test]
    fn drops_are_measured_against_the_largest_recent_count() {
        let mut history = NodeHistory::default();
        for count in [20, 127, 201, 141] {
            assert_eq!(history.dropped(Scope::Content, count), None, "{count}");
            history.record(Scope::Content, count);
        }
        assert_eq!(history.dropped(Scope::Content, 36), Some(201));
        let mut history = NodeHistory::default();
        history.record(Scope::Content, 207);
        assert_eq!(history.dropped(Scope::Content, 59), Some(207));
        let mut history = NodeHistory::default();
        for count in [128, 199, 119, 137] {
            history.record(Scope::Content, count);
        }
        assert_eq!(history.dropped(Scope::Content, 62), Some(199));
        history.reset(Scope::Content, 62);
        assert_eq!(
            history.dropped(Scope::Content, 48),
            None,
            "62 → 48 is the new normal"
        );
    }

    /// Feeds counts as `take_snapshot` does and returns (collapsed, shrunk).
    fn flow(counts: &[usize]) -> (usize, usize) {
        let mut history = NodeHistory::default();
        let (mut collapsed, mut shrunk_count) = (0, 0);
        for &count in counts {
            let baseline = history.baseline(Scope::Content);
            if history.dropped(Scope::Content, count).is_some() {
                collapsed += 1;
                continue;
            }
            if shrunk(baseline, count) {
                shrunk_count += 1;
            }
            history.record(Scope::Content, count);
        }
        (collapsed, shrunk_count)
    }

    #[test]
    fn r4b_counts_split_into_collapsed_shrunk_and_normal() {
        assert_eq!(flow(&[132, 133, 58]), (0, 1), "58/133 is 43.6%");
        assert_eq!(flow(&[175, 203, 139, 140, 93]), (0, 1), "93/203 is 45.8%");
        assert_eq!(flow(&[203, 81]), (1, 0), "81/203 is 39.9%");
        assert_eq!(
            flow(&[203, 102]),
            (0, 0),
            "102/203 is 50.2%: an ordinary change"
        );
        assert_eq!(flow(&[25, 11]), (0, 0), "small trees are never measured");
        assert!(!shrunk(None, 1));
    }

    fn labelled(role: &str, label: &str) -> RawNode {
        raw(
            AxAttrs {
                title: Some(label.to_owned()),
                ..attrs(role)
            },
            vec![],
        )
    }

    fn screen_tree(size: (f64, f64), labels: &[String]) -> RawNode {
        let window = AxAttrs {
            position: Some((0.0, 0.0)),
            size: Some(size),
            ..attrs("AXWindow")
        };
        let items = labels
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let role = if i % 3 == 0 {
                    "AXButton"
                } else {
                    "AXStaticText"
                };
                raw(attrs("AXGroup"), vec![labelled(role, l)])
            })
            .collect();
        raw(window, vec![raw(attrs("AXGroup"), items)])
    }

    fn history_after(tree: &RawNode) -> NodeHistory {
        let mut history = NodeHistory::default();
        history.record(Scope::Content, node_count(tree));
        history.observe(tree);
        history
    }

    #[test]
    fn a_change_between_two_real_screens_is_not_a_shrink() {
        let list: Vec<String> = (0..100).map(|i| format!("메모 {i}")).collect();
        let before = screen_tree((1280.0, 800.0), &list);
        let mut detail: Vec<String> = vec![
            "메모 편집".into(),
            "저장".into(),
            "취소".into(),
            "제목".into(),
        ];
        detail.extend((0..42).map(|i| format!("본문 줄 {i}")));
        let after = screen_tree((1280.0, 800.0), &detail);
        let history = history_after(&before);
        let baseline = history.baseline(Scope::Content);
        let ratio = node_count(&after) * 100 / node_count(&before);
        assert!((41..=50).contains(&ratio), "{ratio}");
        assert!(
            shrunk(baseline, node_count(&after)),
            "the count alone would flag it"
        );
        assert_eq!(
            shrink(baseline, history.last_view(Scope::Content), &after),
            None
        );
        let modal: Vec<String> = ["설정", "일반", "계정", "알림", "닫기"]
            .iter()
            .map(|s| s.to_string())
            .chain((0..41).map(|i| format!("옵션 {i}")))
            .collect();
        let after = screen_tree((1280.0, 800.0), &modal);
        assert!(shrunk(baseline, node_count(&after)));
        assert_eq!(
            shrink(baseline, history.last_view(Scope::Content), &after),
            None
        );
    }

    #[test]
    fn r4b_partial_loss_in_an_unchanged_window_is_a_shrink() {
        let labels: Vec<String> = (0..100).map(|i| format!("항목 {i}")).collect();
        let before = screen_tree((1280.0, 800.0), &labels);
        let after = screen_tree((1280.0, 800.0), &labels[..45]);
        let history = history_after(&before);
        let baseline = history.baseline(Scope::Content);
        let shrink = shrink(baseline, history.last_view(Scope::Content), &after).unwrap();
        assert_eq!(shrink.window_size_changed, Some(false));
        assert_eq!(shrink.new_labels, Some(0));
        assert_eq!(shrink.size_after, Some((1280.0, 800.0)));
        let resized = screen_tree((900.0, 600.0), &labels[..45]);
        let shrink = super::shrink(baseline, history.last_view(Scope::Content), &resized).unwrap();
        assert_eq!(shrink.window_size_changed, Some(true));
        let mut bare = resized.clone();
        bare.attrs.size = None;
        let shrink = super::shrink(baseline, history.last_view(Scope::Content), &bare).unwrap();
        assert_eq!(shrink.window_size_changed, None, "not observed");
        let mut fresh = NodeHistory::default();
        fresh.record(Scope::Content, node_count(&before));
        let shrink = super::shrink(
            fresh.baseline(Scope::Content),
            fresh.last_view(Scope::Content),
            &after,
        )
        .unwrap();
        assert_eq!(
            (shrink.window_size_changed, shrink.new_labels),
            (None, None)
        );
        assert!(history.last_view(Scope::All).is_none());
    }

    #[test]
    fn small_trees_and_ordinary_changes_are_not_drops() {
        let mut history = NodeHistory::default();
        for count in [23, 43, 129] {
            history.record(Scope::Content, count);
        }
        assert_eq!(history.dropped(Scope::Content, 69), None);
        let mut small = NodeHistory::default();
        small.record(Scope::Content, 25);
        assert_eq!(small.dropped(Scope::Content, 5), None);
        assert_eq!(history.dropped(Scope::All, 1), None);
        history.reset(Scope::Content, 40);
        assert_eq!(history.baseline(Scope::Content), Some(40));
        for count in [41, 42, 43, 44, 45, 46] {
            history.record(Scope::Content, count);
        }
        assert_eq!(history.baseline(Scope::Content), Some(46));
    }

    #[test]
    fn the_digest_follows_content_not_position() {
        let label = |value: &str, position: (f64, f64)| AxAttrs {
            value: AxValue::Text(value.into()),
            position: Some(position),
            ..attrs("AXStaticText")
        };
        let tree = |value: &str, position| {
            raw(attrs("AXWindow"), vec![raw(label(value, position), vec![])])
        };
        let (count, before) = digest(&tree("0", (10.0, 10.0)));
        assert_eq!(count, 2);
        assert_eq!(digest(&tree("0", (-3000.0, 900.0))).1, before);
        assert_ne!(digest(&tree("1", (10.0, 10.0))).1, before);
        let checked = AxAttrs {
            selected: Some(true),
            ..attrs("AXCheckBox")
        };
        assert_ne!(attrs_digest(&checked), attrs_digest(&attrs("AXCheckBox")));
    }

    fn attrs(role: &str) -> AxAttrs {
        AxAttrs {
            role: Some(role.to_owned()),
            ..AxAttrs::default()
        }
    }

    fn raw(attrs: AxAttrs, children: Vec<RawNode>) -> RawNode {
        RawNode {
            element: 0,
            attrs,
            children,
        }
    }

    #[test]
    fn an_electron_shell_counts_as_empty_window_content() {
        let close = AxAttrs {
            subrole: Some("AXCloseButton".into()),
            ..attrs("AXButton")
        };
        let menu_bar = raw(
            attrs("AXMenuBar"),
            vec![raw(attrs("AXMenuBarItem"), vec![])],
        );
        // A menu bar and a window with title-bar buttons and empty groups.
        let shell = raw(
            attrs("AXApplication"),
            vec![
                menu_bar.clone(),
                raw(
                    attrs("AXWindow"),
                    vec![
                        raw(close.clone(), vec![]),
                        raw(attrs("AXGroup"), vec![raw(attrs("AXGroup"), vec![])]),
                    ],
                ),
            ],
        );
        assert!(window_content_is_empty(&shell));
        // No window at all.
        assert!(window_content_is_empty(&raw(
            attrs("AXApplication"),
            vec![menu_bar.clone()]
        )));
        // A button inside the window is content, also deep in groups.
        let filled = raw(
            attrs("AXApplication"),
            vec![
                menu_bar,
                raw(
                    attrs("AXWindow"),
                    vec![raw(attrs("AXGroup"), vec![raw(attrs("AXButton"), vec![])])],
                ),
            ],
        );
        assert!(!window_content_is_empty(&filled));
        let named = AxAttrs {
            description: Some("Editor".into()),
            ..attrs("AXGroup")
        };
        let window = raw(
            attrs("AXWindow"),
            vec![raw(close.clone(), vec![]), raw(named.clone(), vec![])],
        );
        assert!(window_content_is_empty(&window));
        assert!(window_content_is_empty(&raw(attrs("AXWindow"), vec![])));
        let text = AxAttrs {
            value: AxValue::Text("Sign in".into()),
            ..attrs("AXStaticText")
        };
        let with_text = raw(
            attrs("AXWindow"),
            vec![raw(named.clone(), vec![raw(text, vec![])])],
        );
        assert!(!window_content_is_empty(&with_text));
        let pressable = AxAttrs {
            actions: vec!["AXPress".into()],
            ..named
        };
        let operable = raw(attrs("AXWindow"), vec![raw(pressable, vec![])]);
        assert!(!window_content_is_empty(&operable));
        let blank = raw(
            attrs("AXWindow"),
            vec![raw(close, vec![]), raw(attrs("AXStaticText"), vec![])],
        );
        assert!(window_content_is_empty(&blank));
        let titled = AxAttrs {
            title: Some("Probe".into()),
            ..attrs("AXWindow")
        };
        let title_label = AxAttrs {
            value: AxValue::Text("Probe".into()),
            ..attrs("AXStaticText")
        };
        let shell = raw(
            titled.clone(),
            vec![
                raw(title_label.clone(), vec![]),
                raw(attrs("AXGroup"), vec![]),
            ],
        );
        assert!(window_content_is_empty(&shell));
        let other_text = AxAttrs {
            value: AxValue::Text("Welcome".into()),
            ..attrs("AXStaticText")
        };
        let page = raw(
            titled,
            vec![raw(title_label, vec![]), raw(other_text, vec![])],
        );
        assert!(!window_content_is_empty(&page));
    }

    #[test]
    fn a_collapsed_flutter_tree_is_recognised() {
        let at = |role: &str, w: f64, h: f64| AxAttrs {
            position: Some((100.0, 100.0)),
            size: Some((w, h)),
            ..attrs(role)
        };
        let close = AxAttrs {
            subrole: Some("AXCloseButton".into()),
            ..at("AXButton", 14.0, 16.0)
        };
        let press = AxAttrs {
            actions: vec!["AXPress".into()],
            ..at("AXGroup", 1280.0, 800.0)
        };
        let window = |children| raw(at("AXWindow", 1280.0, 828.0), children);
        let collapsed = window(vec![
            raw(close.clone(), vec![]),
            raw(
                at("AXGroup", 1280.0, 800.0),
                vec![raw(press.clone(), vec![])],
            ),
        ]);
        assert_eq!(collapse(&collapsed), Some("window_wide_press_group"));
        assert!(!window_content_is_empty(&collapsed));
        assert_eq!(node_count(&collapsed), 4);

        let oversized = window(vec![raw(
            at("AXGroup", 2560.0, 1600.0),
            vec![raw(at("AXButton", 80.0, 30.0), vec![])],
        )]);
        assert_eq!(collapse(&oversized), Some("bounds_exceed_window"));

        let label = AxAttrs {
            value: AxValue::Text("Count: 3".into()),
            ..at("AXStaticText", 80.0, 20.0)
        };
        let healthy = window(vec![
            raw(close, vec![]),
            raw(
                at("AXGroup", 1280.0, 800.0),
                vec![raw(press, vec![]), raw(label, vec![])],
            ),
        ]);
        assert_eq!(collapse(&healthy), None);
        let scrolled = window(vec![raw(
            at("AXScrollArea", 1280.0, 800.0),
            vec![raw(
                at("AXGroup", 1280.0, 4000.0),
                vec![raw(at("AXButton", 80.0, 30.0), vec![])],
            )],
        )]);
        assert_eq!(collapse(&scrolled), None);
        let app = raw(attrs("AXApplication"), vec![collapsed]);
        assert_eq!(collapse(&app), Some("window_wide_press_group"));
    }

    #[test]
    fn nodes_carry_window_relative_bounds_actions_and_region() {
        let button = AxAttrs {
            title: Some("OK".into()),
            position: Some((130.0, 250.0)),
            size: Some((80.0, 24.0)),
            actions: vec!["AXPress".into(), "AXShowMenu".into(), "AXCustom".into()],
            role_description: Some("button".into()),
            help: Some("  ".into()),
            dom_identifier: Some("ok-button".into()),
            ..attrs("AXButton")
        };
        let window = AxAttrs {
            position: Some((100.0, 200.0)),
            size: Some((400.0, 300.0)),
            ..attrs("AXWindow")
        };
        let menu = AxAttrs {
            position: Some((0.0, 0.0)),
            size: Some((1000.0, 24.0)),
            ..attrs("AXMenuBar")
        };
        let app = raw(
            attrs("AXApplication"),
            vec![raw(menu, vec![]), raw(window, vec![raw(button, vec![])])],
        );
        let node = convert(&app);
        assert_eq!(node.bounds, None);
        assert_eq!(node.children[0].region, Some(Region::Menubar));
        assert_eq!(node.children[0].bounds, None, "outside any window");
        let window = &node.children[1];
        assert_eq!(
            window.bounds,
            Some(Bounds {
                x: 0.0,
                y: 0.0,
                w: 400.0,
                h: 300.0
            })
        );
        let button = &window.children[0];
        assert_eq!(
            button.bounds,
            Some(Bounds {
                x: 30.0,
                y: 50.0,
                w: 80.0,
                h: 24.0
            })
        );
        assert_eq!(button.actions, ["press", "show-menu"]);
        assert_eq!(button.region, None);
        assert_eq!(
            button.platform,
            Some(serde_json::json!({"role_description": "button", "dom_id": "ok-button"}))
        );
        let counts = node.region_counts();
        assert_eq!((counts.content_nodes, counts.menubar_nodes), (3, 1));
    }

    #[test]
    fn roles_map_to_qracer_names() {
        assert_eq!(role_name(Some("AXButton"), None), "button");
        assert_eq!(
            role_name(Some("AXTextField"), Some("AXSearchField")),
            "searchbox"
        );
        assert_eq!(
            role_name(Some("AXWindow"), Some("AXStandardWindow")),
            "window"
        );
        assert_eq!(role_name(Some("AXWindow"), Some("AXDialog")), "dialog");
        assert_eq!(role_name(Some("AXRadioButton"), Some("AXTabButton")), "tab");
        assert_eq!(role_name(Some("AXCheckBox"), Some("AXSwitch")), "switch");
        assert_eq!(role_name(Some("AXRuler"), None), "ruler");
        assert_eq!(role_name(Some("Custom"), None), "custom");
        assert_eq!(role_name(None, None), "unknown");
    }

    #[test]
    fn attributes_become_name_value_and_states() {
        let field = AxAttrs {
            title: Some("  ".into()),
            description: Some("Title".into()),
            value: AxValue::Text("hello".into()),
            focused: Some(true),
            enabled: Some(true),
            ..attrs("AXTextField")
        };
        let node = node_of(3, &field);
        assert_eq!(node.element, 3);
        assert_eq!(node.role, "textbox");
        assert_eq!(
            node.name.as_deref(),
            Some("Title"),
            "blank title falls back"
        );
        assert_eq!(node.value.as_deref(), Some("hello"));
        assert_eq!(node.states, ["focused"]);

        let secure = AxAttrs {
            title: Some("Account".into()),
            subrole: Some("AXSecureTextField".into()),
            value: AxValue::Text("••••".into()),
            ..attrs("AXTextField")
        };
        let node = node_of(5, &secure);
        assert_eq!(node.role, "textbox", "selectors keep the field's role");
        assert!(node.states.iter().any(|s| s == "protected"));
        assert!(qracer_core::privacy::is_sensitive(&node));

        let checkbox = AxAttrs {
            title: Some("Done".into()),
            value: AxValue::Number(1.0),
            enabled: Some(false),
            ..attrs("AXCheckBox")
        };
        let node = node_of(4, &checkbox);
        assert_eq!(node.value, None, "check state is a state, not a value");
        assert_eq!(node.states, ["disabled", "checked"]);
        let mixed = AxAttrs {
            value: AxValue::Number(2.0),
            ..attrs("AXCheckBox")
        };
        assert_eq!(node_of(5, &mixed).states, ["mixed"]);

        let slider = AxAttrs {
            value: AxValue::Number(40.0),
            ..attrs("AXSlider")
        };
        assert_eq!(node_of(6, &slider).value.as_deref(), Some("40"));
        let fraction = AxAttrs {
            value: AxValue::Number(0.25),
            ..attrs("AXSlider")
        };
        assert_eq!(node_of(7, &fraction).value.as_deref(), Some("0.25"));

        let row = AxAttrs {
            selected: Some(true),
            expanded: Some(false),
            ..attrs("AXRow")
        };
        assert_eq!(node_of(8, &row).states, ["selected", "collapsed"]);
        let window = AxAttrs {
            minimized: Some(true),
            modal: Some(true),
            value: AxValue::Other("AXValue".into()),
            ..attrs("AXWindow")
        };
        let node = node_of(9, &window);
        assert_eq!(node.states, ["minimized", "modal"]);
        assert_eq!(node.value, None);
    }

    #[test]
    fn flutter_expanded_raw_values_do_not_claim_app_state() {
        let attrs = AxAttrs {
            expanded: Some(false),
            selected: Some(true),
            ..attrs("AXRow")
        };
        let native = node_of(1, &attrs);
        assert!(native.states.iter().any(|state| state == "collapsed"));
        let window = Node {
            role: "window".into(),
            states: vec!["collapsed".into()],
            bounds: Some(Bounds {
                x: 0.0,
                y: 0.0,
                w: 800.0,
                h: 632.0,
            }),
            children: vec![
                Node {
                    role: "group".into(),
                    bounds: Some(Bounds {
                        x: 0.0,
                        y: 32.0,
                        w: 800.0,
                        h: 600.0,
                    }),
                    children: vec![native.clone()],
                    ..Node::default()
                },
                native.clone(),
            ],
            ..Node::default()
        };
        let root = Node {
            children: vec![
                window,
                Node {
                    role: "menubar".into(),
                    region: Some(Region::Menubar),
                    children: vec![native],
                    ..Node::default()
                },
            ],
            ..Node::default()
        };
        let flutter = without_unreliable_expanded(root);
        let body = &flutter.children[0].children[0].children[0];
        assert_eq!(body.states, ["selected"]);
        assert_eq!(body.platform.as_ref().unwrap()["ax_expanded"], false);
        assert_eq!(
            body.platform.as_ref().unwrap()["expanded_state_reliable"],
            false
        );
        assert_eq!(flutter.children[0].states, ["collapsed"]);
        assert_eq!(
            flutter.children[0].children[1].states,
            ["selected", "collapsed"]
        );
        assert_eq!(
            flutter.children[1].children[0].states,
            ["selected", "collapsed"]
        );
    }

    #[test]
    fn trees_keep_walk_numbers() {
        let raw = RawNode {
            element: 1,
            attrs: attrs("AXWindow"),
            children: vec![
                RawNode {
                    element: 2,
                    attrs: attrs("AXButton"),
                    children: vec![],
                },
                RawNode {
                    element: 3,
                    attrs: attrs("AXGroup"),
                    children: vec![RawNode {
                        element: 4,
                        attrs: attrs("AXStaticText"),
                        children: vec![],
                    }],
                },
            ],
        };
        let node = convert(&raw);
        let mut seen = Vec::new();
        node.walk(&mut |n| seen.push((n.element, n.role.clone())));
        assert_eq!(
            seen,
            [
                (1, "window".to_owned()),
                (2, "button".to_owned()),
                (3, "group".to_owned()),
                (4, "text".to_owned())
            ]
        );
    }

    #[test]
    fn budget_cuts_by_nodes_depth_and_time() {
        let mut budget = Budget::new(2, 1, Duration::from_secs(60));
        assert!(budget.admit(0));
        assert!(!budget.admit(2), "too deep");
        assert!(budget.admit(1));
        assert!(!budget.admit(1), "out of nodes");
        assert_eq!(budget.cuts(), [Cut::Depth, Cut::Nodes]);
        assert!(!budget.out_of_time());

        let mut late = Budget::new(10, 10, Duration::ZERO);
        assert!(!late.admit(0));
        assert!(late.out_of_time());
        assert_eq!(late.cuts()[0].reason(), "snapshot_timeout");
    }
}
