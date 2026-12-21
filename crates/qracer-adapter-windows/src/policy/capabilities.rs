use super::*;

/// How each action is carried out.
///
/// - UIA patterns are `semantic`: Invoke (`press`), Toggle, SelectionItem
///   (`select`), ExpandCollapse (`show-menu`), Value and RangeValue
///   (`set-value`, `increment`, `decrement`), ScrollItem
///   (`scroll-into-view`). None of them needs the foreground.
/// - `focus` is `IUIAutomationElement::SetFocus`, which activates the
///   element's top-level window: semantic, but it needs the foreground.
///   `raise` brings the window to the front (`SetForegroundWindow`): the
///   same.
/// - `type-text` and `key` post WM_CHAR / WM_KEYDOWN / WM_KEYUP to the
///   element's own window (`PostMessage`): `targeted-input`. Whether a
///   program handles posted keyboard messages differs: classic Win32
///   controls do; many WPF, UWP and Chromium-based windows ignore them, and
///   programs that read the real keyboard state (`GetKeyState`) do not see
///   posted modifiers, so chords with modifiers are refused.
/// - `confirm` and `cancel` have no UIA pattern: unsupported.
pub fn action_capabilities() -> BTreeMap<ActionOp, ActionCapability> {
    let with = |support, input_class, needs_foreground| ActionCapability {
        support,
        input_class,
        needs_foreground,
        point: false,
        human: None,
    };
    let mut actions = BTreeMap::new();
    for op in [
        ActionOp::Press,
        ActionOp::SetValue,
        ActionOp::Toggle,
        ActionOp::Select,
        ActionOp::ScrollIntoView,
        ActionOp::Increment,
        ActionOp::Decrement,
        ActionOp::ShowMenu,
    ] {
        actions.insert(op, with(Support::Supported, InputClass::Semantic, false));
    }
    for op in [ActionOp::Focus, ActionOp::Raise] {
        actions.insert(op, with(Support::Supported, InputClass::Semantic, true));
    }
    for op in [ActionOp::TypeText, ActionOp::Key] {
        actions.insert(
            op,
            with(Support::Supported, InputClass::TargetedInput, false),
        );
    }
    for op in [
        ActionOp::Click,
        ActionOp::DoubleClick,
        ActionOp::RightClick,
        ActionOp::Drag,
        ActionOp::Scroll,
    ] {
        actions.insert(
            op,
            ActionCapability {
                point: true,
                ..with(Support::Supported, InputClass::GlobalInput, true)
            },
        );
    }
    for op in [
        ActionOp::Confirm,
        ActionOp::Cancel,
        ActionOp::SelectText,
        ActionOp::ReplaceText,
    ] {
        actions.insert(op, with(Support::Unsupported, InputClass::Semantic, false));
    }
    actions.insert(
        ActionOp::Hover,
        with(Support::Unsupported, InputClass::GlobalInput, true),
    );
    actions
}

pub fn capabilities() -> Capabilities {
    Capabilities {
        snapshot: Support::Supported,
        screenshot: Support::Supported,
        actions: action_capabilities(),
        permission_details: BTreeMap::new(),
        unsupported_details: unsupported_details(),
        partial_details: BTreeMap::new(),
        default_input: qracer_core::adapter::InputMode::Semantic,
        batch: Support::Unsupported,
    }
}

pub fn unsupported_details() -> BTreeMap<String, PermissionDetail> {
    BTreeMap::from([(
        ActionOp::Hover.as_str().to_owned(),
        PermissionDetail {
            message: "hover is not supported on Windows: it needs the real cursor to stay on \
                      the target, and qracer puts the cursor back after every pointer action"
                .to_owned(),
            details: json!({"reason": "cursor_restored"}),
        },
    )])
}
