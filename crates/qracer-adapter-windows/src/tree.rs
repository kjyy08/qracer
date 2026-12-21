//! Turning UI Automation element properties into qracer nodes, and the
//! limits of one snapshot walk. Pure data: the UIA calls that fill
//! [`UiaProps`] live in the Windows-only part of the crate.

use std::time::{Duration, Instant};

use qracer_core::adapter::Node;

use crate::policy;

/// Patterns an element supports, as far as nodes and actions care.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Patterns {
    pub invoke: bool,
    pub toggle: bool,
    pub selection_item: bool,
    pub expand_collapse: bool,
    pub value: bool,
    pub range_value: bool,
    pub scroll_item: bool,
    pub window: bool,
}

impl Patterns {
    /// Whether the value is read-only: the Value pattern's flag, else the
    /// RangeValue pattern's (the one whose value the node shows).
    pub fn read_only(&self, value: Option<bool>, range_value: Option<bool>) -> Option<bool> {
        if self.value {
            value
        } else if self.range_value {
            range_value
        } else {
            None
        }
    }

    pub fn names(&self) -> Vec<&'static str> {
        [
            (self.invoke, "invoke"),
            (self.toggle, "toggle"),
            (self.selection_item, "selection_item"),
            (self.expand_collapse, "expand_collapse"),
            (self.value, "value"),
            (self.range_value, "range_value"),
            (self.scroll_item, "scroll_item"),
            (self.window, "window"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect()
    }
}

/// ToggleState values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toggle {
    Off,
    On,
    Indeterminate,
}

/// ExpandCollapseState values that matter for a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expand {
    Collapsed,
    Expanded,
    /// Partially expanded or a leaf: no state shown.
    Other,
}

/// The properties of one UIA element that a node is made from.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UiaProps {
    /// UIA_ControlTypePropertyId value (`UIA_ButtonControlTypeId` = 50000…).
    pub control_type: i32,
    pub name: Option<String>,
    pub automation_id: Option<String>,
    pub class_name: Option<String>,
    /// The element has a window of its own (UIA_NativeWindowHandle is not
    /// 0): a classic Win32 control, not a windowless WPF or UWP one.
    pub own_window: bool,
    /// Value pattern's value, or RangeValue's as text.
    pub value: Option<String>,
    pub enabled: Option<bool>,
    pub focused: Option<bool>,
    pub offscreen: Option<bool>,
    pub selected: Option<bool>,
    pub toggle: Option<Toggle>,
    pub expand: Option<Expand>,
    pub read_only: Option<bool>,
    pub patterns: Patterns,
}

/// An element walked from UIA, numbered in walk order (pre-order).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RawNode {
    pub element: u32,
    pub props: UiaProps,
    pub children: Vec<RawNode>,
}

/// The control type of the synthetic root that holds several top-level
/// windows of one process (not a UIA control type).
pub const APPLICATION: i32 = -1;

/// qracer role for a UIA control type id (UIAutomationClient.h,
/// `UIA_*ControlTypeId`).
pub fn role_name(control_type: i32) -> &'static str {
    match control_type {
        APPLICATION => "application",
        50000 => "button",
        50001 => "calendar",
        50002 => "checkbox",
        50003 => "combobox",
        50004 => "textbox", // Edit
        50005 => "link",    // Hyperlink
        50006 => "image",
        50007 => "listitem",
        50008 => "list",
        50009 => "menu",
        50010 => "menubar",
        50011 => "menuitem",
        50012 => "progressbar",
        50013 => "radio",
        50014 => "scrollbar",
        50015 => "slider",
        50016 => "spinbutton", // Spinner
        50017 => "statusbar",
        50018 => "tablist", // Tab
        50019 => "tab",     // TabItem
        50020 => "text",
        50021 => "toolbar",
        50022 => "tooltip",
        50023 => "tree",
        50024 => "treeitem",
        50025 => "custom",
        50026 => "group",
        50027 => "thumb",
        50028 => "grid", // DataGrid
        50029 => "row",  // DataItem
        50030 => "document",
        50031 => "button", // SplitButton
        50032 => "window",
        50033 => "pane",
        50034 => "header",
        50035 => "columnheader", // HeaderItem
        50036 => "table",
        50037 => "titlebar",
        50038 => "separator",
        50039 => "semanticzoom",
        50040 => "appbar",
        _ => "unknown",
    }
}

fn non_empty(text: &Option<String>) -> Option<String> {
    text.as_ref()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

/// One node without children.
pub fn node_of(element: u32, props: &UiaProps) -> Node {
    let role = role_name(props.control_type).to_owned();
    let mut states = Vec::new();
    if props.enabled == Some(false) {
        states.push("disabled".to_owned());
    }
    if props.focused == Some(true) {
        states.push("focused".to_owned());
    }
    if props.selected == Some(true) {
        states.push("selected".to_owned());
    }
    match props.toggle {
        Some(Toggle::On) => states.push("checked".to_owned()),
        Some(Toggle::Indeterminate) => states.push("mixed".to_owned()),
        Some(Toggle::Off) | None => {}
    }
    match props.expand {
        Some(Expand::Expanded) => states.push("expanded".to_owned()),
        Some(Expand::Collapsed) => states.push("collapsed".to_owned()),
        Some(Expand::Other) | None => {}
    }
    if props.offscreen == Some(true) {
        states.push("offscreen".to_owned());
    }
    if props.read_only == Some(true) {
        states.push("readonly".to_owned());
    }
    Node {
        element,
        role,
        name: non_empty(&props.name).or_else(|| non_empty(&props.automation_id)),
        value: props.value.clone(),
        states,
        children: Vec::new(),
        platform: Some(platform_of(props)),
        ..Node::default()
    }
}

/// The Windows identifiers of an element, kept on its node.
pub fn platform_of(props: &UiaProps) -> serde_json::Value {
    let mut platform = serde_json::json!({
        "control_type": props.control_type,
        "patterns": props.patterns.names(),
    });
    if let Some(id) = non_empty(&props.automation_id) {
        platform["automation_id"] = id.into();
    }
    if let Some(class) = non_empty(&props.class_name) {
        platform["class_name"] = class.into();
    }
    // Actions that need --allow-foreground on this element although the
    // capability table says otherwise (press on a classic Win32 button).
    let ops = policy::element_foreground_ops(
        props.own_window,
        props.class_name.as_deref(),
        props.patterns.invoke,
    );
    if !ops.is_empty() {
        platform["needs_foreground"] = ops.into();
    }
    platform
}

/// The node tree of a walked element tree.
pub fn convert(raw: &RawNode) -> Node {
    let mut node = node_of(raw.element, &raw.props);
    node.children = raw.children.iter().map(convert).collect();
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

    /// Whether the time is spent: then [`Cut::Time`] is recorded, and the
    /// walk makes no further UIA calls (each may block up to the
    /// transaction timeout, which the wait does not cover more than once).
    pub fn out_of_time(&mut self) -> bool {
        if Instant::now() >= self.deadline {
            self.cut(Cut::Time);
            return true;
        }
        false
    }

    /// The limits that left nodes out, in the order they were hit.
    pub fn cuts(&self) -> &[Cut] {
        &self.cuts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_types_map_to_roles() {
        assert_eq!(role_name(50000), "button");
        assert_eq!(role_name(50004), "textbox");
        assert_eq!(role_name(50032), "window");
        assert_eq!(role_name(50040), "appbar");
        assert_eq!(role_name(1), "unknown");
        assert_eq!(role_name(APPLICATION), "application");
    }

    #[test]
    fn nodes_carry_names_values_and_states() {
        let props = UiaProps {
            control_type: 50002,
            name: Some("  Bold ".into()),
            automation_id: Some("bold".into()),
            enabled: Some(false),
            toggle: Some(Toggle::On),
            patterns: Patterns {
                toggle: true,
                ..Patterns::default()
            },
            ..UiaProps::default()
        };
        let node = node_of(3, &props);
        assert_eq!(node.element, 3);
        assert_eq!(node.role, "checkbox");
        assert_eq!(node.name.as_deref(), Some("Bold"));
        assert_eq!(node.states, vec!["disabled", "checked"]);
        let platform = node.platform.unwrap();
        assert_eq!(platform["automation_id"], "bold");
        assert_eq!(platform["control_type"], 50002);
        assert_eq!(platform["patterns"], serde_json::json!(["toggle"]));
        assert!(platform.get("needs_foreground").is_none(), "{platform}");

        // A classic Win32 push button says that press needs the
        // foreground; a windowless one with the same class name does not.
        let mut button = UiaProps {
            control_type: 50000,
            name: Some("Add item".into()),
            class_name: Some("Button".into()),
            own_window: true,
            patterns: Patterns {
                invoke: true,
                ..Patterns::default()
            },
            ..UiaProps::default()
        };
        let platform = node_of(4, &button).platform.unwrap();
        assert_eq!(platform["needs_foreground"], serde_json::json!(["press"]));
        button.own_window = false;
        let platform = node_of(4, &button).platform.unwrap();
        assert!(platform.get("needs_foreground").is_none(), "{platform}");
        // A Win32 checkbox (Toggle) and group box (no pattern) are Button
        // windows too, but press has no Invoke to use on them: no marker.
        for (control_type, patterns) in [
            (
                50002,
                Patterns {
                    toggle: true,
                    ..Patterns::default()
                },
            ),
            (50026, Patterns::default()),
        ] {
            let props = UiaProps {
                control_type,
                class_name: Some("Button".into()),
                own_window: true,
                patterns,
                ..UiaProps::default()
            };
            let platform = node_of(5, &props).platform.unwrap();
            assert!(platform.get("needs_foreground").is_none(), "{platform}");
        }

        // AutomationId names an element without a Name.
        let props = UiaProps {
            control_type: 50004,
            automation_id: Some("title".into()),
            value: Some("hello".into()),
            expand: Some(Expand::Collapsed),
            offscreen: Some(true),
            ..UiaProps::default()
        };
        let node = node_of(1, &props);
        assert_eq!(node.name.as_deref(), Some("title"));
        assert_eq!(node.value.as_deref(), Some("hello"));
        assert_eq!(node.states, vec!["collapsed", "offscreen"]);
    }

    #[test]
    fn convert_keeps_the_walk_order_and_children() {
        let raw = RawNode {
            element: 1,
            props: UiaProps {
                control_type: 50032,
                ..UiaProps::default()
            },
            children: vec![RawNode {
                element: 2,
                props: UiaProps {
                    control_type: 50000,
                    name: Some("Add item".into()),
                    ..UiaProps::default()
                },
                children: vec![],
            }],
        };
        let node = convert(&raw);
        assert_eq!(node.children[0].element, 2);
        assert_eq!(node.children[0].name.as_deref(), Some("Add item"));
    }

    #[test]
    fn patterns_list_their_names() {
        let patterns = Patterns {
            invoke: true,
            range_value: true,
            ..Patterns::default()
        };
        assert_eq!(patterns.names(), vec!["invoke", "range_value"]);
    }

    #[test]
    fn read_only_comes_from_the_pattern_that_gives_the_value() {
        let value = Patterns {
            value: true,
            range_value: true,
            ..Patterns::default()
        };
        assert_eq!(value.read_only(Some(true), Some(false)), Some(true));
        let range = Patterns {
            range_value: true,
            ..Patterns::default()
        };
        assert_eq!(range.read_only(Some(false), Some(true)), Some(true));
        assert_eq!(Patterns::default().read_only(Some(true), Some(true)), None);
        let props = UiaProps {
            control_type: 50004,
            read_only: value.read_only(Some(true), None),
            patterns: value,
            ..UiaProps::default()
        };
        let node = convert(&RawNode {
            element: 1,
            props,
            children: Vec::new(),
        });
        assert!(node.states.contains(&"readonly".to_owned()), "{node:?}");
    }

    #[test]
    fn the_budget_cuts_by_nodes_depth_and_time() {
        let mut budget = Budget::new(2, 1, Duration::from_secs(10));
        assert!(budget.admit(0));
        assert!(!budget.admit(2));
        assert!(budget.admit(1));
        assert!(!budget.admit(1));
        assert_eq!(budget.cuts(), &[Cut::Depth, Cut::Nodes]);
        let mut budget = Budget::new(5, 5, Duration::ZERO);
        assert!(!budget.admit(0));
        assert_eq!(budget.cuts()[0].reason(), "snapshot_timeout");
    }

    #[test]
    fn running_out_of_time_is_recorded_once_and_admits_nothing() {
        let mut budget = Budget::new(5, 5, Duration::from_secs(10));
        assert!(!budget.out_of_time());
        assert!(budget.cuts().is_empty());
        let mut budget = Budget::new(5, 5, Duration::ZERO);
        assert!(budget.out_of_time());
        assert!(budget.out_of_time());
        assert!(!budget.admit(0));
        assert_eq!(budget.cuts(), &[Cut::Time]);
    }
}
