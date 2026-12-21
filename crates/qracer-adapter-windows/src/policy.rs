//! The capability table, the decisions the adapter makes before it acts
//! (integrity levels, desktops, clicks) and the mapping of UI Automation
//! failures to qracer errors. Pure data, tested on every OS.

use std::collections::BTreeMap;

use qracer_core::adapter::{
    ActionCapability, ActionOp, Bounds, Capabilities, InputClass, PermissionDetail, ScrollBy,
    Support, WindowPoint,
};
use qracer_core::{Error, ErrorCode};
use serde_json::{Value, json};

mod capabilities;
pub use capabilities::*;
mod geometry;
pub use geometry::*;
mod errors;
pub use errors::*;
mod guards;
pub use guards::*;
mod shot_policy;
pub use shot_policy::*;
mod selection;
pub use selection::*;

#[cfg(test)]
mod tests {

    #[test]
    fn windows_without_area_are_not_targets() {
        assert!(has_area((10, 10, 400, 300)));
        assert!(!has_area((0, 0, 0, 0))); // a pseudo console window
        assert!(!has_area((5, 5, 5, 40)));
        assert!(!has_area((5, 40, 90, 40)));
    }

    #[test]
    fn overlapping_rectangles_share_a_pixel() {
        let frame = (100, 100, 300, 200);
        assert!(rects_overlap(frame, (0, 0, 101, 101)));
        assert!(rects_overlap(frame, (150, 150, 160, 160)));
        assert!(rects_overlap(frame, (0, 0, 1000, 1000)));
        // Touching edges share no pixel (right and bottom are exclusive).
        assert!(!rects_overlap(frame, (300, 100, 400, 200)));
        assert!(!rects_overlap(frame, (0, 0, 100, 100)));
        assert!(!rects_overlap(frame, (100, 200, 300, 250)));
        // Empty rectangles cover nothing.
        assert!(!rects_overlap(frame, (150, 150, 150, 160)));
    }
    use super::*;

    #[test]
    fn the_table_declares_input_classes_and_foreground_needs() {
        let actions = action_capabilities();
        assert_eq!(actions.len(), ActionOp::ALL.len());
        let press = &actions[&ActionOp::Press];
        assert_eq!(press.input_class, InputClass::Semantic);
        assert!(!press.needs_foreground);
        assert!(actions[&ActionOp::Focus].needs_foreground);
        assert!(actions[&ActionOp::Raise].needs_foreground);
        assert_eq!(
            actions[&ActionOp::TypeText].input_class,
            InputClass::TargetedInput
        );
        assert!(!actions[&ActionOp::Key].needs_foreground);
        let click = &actions[&ActionOp::Click];
        assert_eq!(click.input_class, InputClass::GlobalInput);
        assert!(click.needs_foreground);
        assert_eq!(actions[&ActionOp::Confirm].support, Support::Unsupported);
        for op in ActionOp::ALL.into_iter().filter(|op| op.takes_point()) {
            let declared = &actions[&op];
            if op == ActionOp::Hover {
                assert_eq!(declared.support, Support::Unsupported);
                continue;
            }
            assert!(declared.point && declared.needs_foreground, "{op:?}");
            assert_eq!(declared.support, Support::Supported);
        }
        assert_eq!(
            capabilities().unsupported_details["hover"].details["reason"],
            "cursor_restored"
        );
    }

    #[test]
    fn window_points_become_screen_points_inside_the_frame() {
        let frame = (100, 200, 500, 500);
        assert_eq!(
            frame_bounds(frame),
            Bounds {
                x: 100.0,
                y: 200.0,
                w: 400.0,
                h: 300.0
            }
        );
        assert_eq!(
            to_screen(frame, WindowPoint { x: 10.6, y: 0.0 }).unwrap(),
            (110, 200)
        );
        let outside = to_screen(frame, WindowPoint { x: 400.0, y: 5.0 }).unwrap_err();
        assert_eq!(outside.details["reason"], "point_outside_window");
        assert!(inside(frame, (100, 200)));
        assert!(!inside(frame, (500, 200)));
        assert_eq!(absolute((0, 0), (0, 0, 1920, 1080)), (0, 0));
        assert_eq!(absolute((1919, 1079), (0, 0, 1920, 1080)), (65_535, 65_535));
        assert_eq!(absolute((-1920, 0), (-1920, 0, 3840, 1080)), (0, 0));
    }

    #[test]
    fn pointer_actions_become_mouse_steps() {
        use MouseStep::*;
        let double = pointer_steps(ActionOp::DoubleClick, (5, 6), None, (0, 0)).unwrap();
        assert_eq!(
            double,
            [
                Move { x: 5, y: 6 },
                Down(MouseButton::Left),
                Up(MouseButton::Left),
                Down(MouseButton::Left),
                Up(MouseButton::Left)
            ]
        );
        let right = pointer_steps(ActionOp::RightClick, (5, 6), None, (0, 0)).unwrap();
        assert_eq!(right[1], Down(MouseButton::Right));
        assert!(pointer_steps(ActionOp::Drag, (0, 0), None, (0, 0)).is_err());
        let drag = pointer_steps(ActionOp::Drag, (0, 0), Some((80, 40)), (0, 0)).unwrap();
        assert_eq!(drag.len(), 2 + DRAG_STEPS as usize + 1);
        assert_eq!(drag[2], Move { x: 10, y: 5 });
        assert_eq!(drag[DRAG_STEPS as usize + 1], Move { x: 80, y: 40 });
        let wheel = wheel_amounts(Some(ScrollBy::Delta { dx: 48.0, dy: 96.0 }), 500.0);
        assert_eq!(wheel, (120, -240));
        assert_eq!(wheel_amounts(Some(ScrollBy::Pages(-1.0)), 400.0), (0, 900));
        let scroll = pointer_steps(ActionOp::Scroll, (1, 2), None, wheel).unwrap();
        assert_eq!(
            scroll,
            [
                Move { x: 1, y: 2 },
                Wheel {
                    horizontal: false,
                    amount: -240
                },
                Wheel {
                    horizontal: true,
                    amount: 120
                }
            ]
        );
        assert!(pointer_steps(ActionOp::Press, (1, 2), None, (0, 0)).is_err());
        assert_eq!(landing_points(&drag), [(0, 0), (80, 40)]);
        assert_eq!(landing_points(&double), [(5, 6)]);
        assert_eq!(landing_points(&scroll), [(1, 2)]);
    }

    #[test]
    fn an_owner_at_the_controls_holds_back_the_cursor() {
        user_active(None).unwrap();
        user_active(Some(USER_IDLE_MIN_MS)).unwrap();
        let busy = user_active(Some(120)).unwrap_err();
        assert_eq!(busy.details["reason"], "user_active");
        assert_eq!(busy.details["input_idle_ms"], 120);
        assert_eq!(busy.details["clicked"], false);
        let guard = pointer_guard(
            Some((1, 2)),
            Some((1, 2)),
            Some(0x10),
            Some(0x20),
            Some(900),
        );
        assert_eq!(guard["cursor_restored"], true);
        assert_eq!(guard["foreground_restored"], false);
        assert_eq!(guard["foreground_window"]["after"], "0x20");
        ready_to_send(0x10, Some(0x10), &[Some(0x10), Some(0x10)], Some(900)).unwrap();
        let covered_end =
            ready_to_send(0x10, Some(0x10), &[Some(0x10), Some(0x20)], Some(900)).unwrap_err();
        assert_eq!(covered_end.details["reason"], "point_covered");
        let touched = ready_to_send(0x10, Some(0x10), &[Some(0x10)], Some(50)).unwrap_err();
        assert_eq!(touched.details["reason"], "user_active");
        let lost = pointer_guard(Some((1, 2)), Some((3, 2)), Some(0x10), Some(0x10), None);
        assert_eq!(lost["cursor_restored"], false);
        assert_eq!(lost["foreground_restored"], true);
    }

    #[test]
    fn higher_integrity_targets_are_permission_denied() {
        check_integrity(integrity::MEDIUM, Some(integrity::MEDIUM), 9).unwrap();
        check_integrity(integrity::HIGH, Some(integrity::MEDIUM), 9).unwrap();
        let error = check_integrity(integrity::MEDIUM, Some(integrity::HIGH), 9).unwrap_err();
        assert_eq!(error.code, ErrorCode::PermissionDenied);
        assert_eq!(error.details["reason"], "higher_integrity");
        assert!(error.message.contains("administrator"), "{}", error.message);
        let error = check_integrity(integrity::MEDIUM, None, 9).unwrap_err();
        assert_eq!(error.code, ErrorCode::PermissionDenied);
    }

    #[test]
    fn secure_and_missing_desktops_are_permission_denied() {
        check_desktop(InputDesktop::Default, Some("Default")).unwrap();
        let error = check_desktop(InputDesktop::Other, Some("Winlogon")).unwrap_err();
        assert_eq!(error.code, ErrorCode::PermissionDenied);
        assert_eq!(error.details["reason"], "secure_desktop");
        let error = check_desktop(InputDesktop::Unavailable, None).unwrap_err();
        assert_eq!(error.code, ErrorCode::PermissionDenied);
        assert_eq!(error.details["reason"], "no_interactive_desktop");
    }

    #[test]
    fn uia_failures_map_to_qracer_errors() {
        use hresult::*;
        let code = |hr| uia_failure(hr, "Invoke on e1").code;
        assert_eq!(code(UIA_E_ELEMENTNOTAVAILABLE), ErrorCode::StaleRef);
        assert_eq!(code(RPC_E_DISCONNECTED), ErrorCode::StaleRef);
        assert_eq!(code(UIA_E_TIMEOUT), ErrorCode::Timeout);
        assert_eq!(code(E_ACCESSDENIED), ErrorCode::PermissionDenied);
        let error = uia_failure(UIA_E_NOTSUPPORTED, "x");
        assert_eq!(error.code, ErrorCode::AdapterFailed);
        assert_eq!(error.details["reason"], "not_supported_by_element");
        assert_eq!(error.details["hresult"], "0x80040204");
        assert_eq!(
            uia_failure(UIA_E_ELEMENTNOTENABLED, "x").details["reason"],
            "element_disabled"
        );
        assert_eq!(uia_failure(-1, "x").details["reason"], "uia_failure");
        let missing = pattern_missing(ActionOp::Toggle, "Toggle", 4);
        assert_eq!(missing.details["reason"], "not_supported_by_element");
        assert!(missing.message.contains("e4"));
    }

    fn refusal(result: Result<(), Error>) -> String {
        let error = result.unwrap_err();
        assert_eq!(error.code, ErrorCode::AdapterFailed, "{error:?}");
        assert_eq!(error.details["clicked"], false);
        error.details["reason"].as_str().unwrap().to_owned()
    }

    #[test]
    fn clicks_need_a_visible_foreground_window_on_top_at_the_point() {
        click_target_visible(false, true).unwrap();
        assert_eq!(
            refusal(click_target_visible(true, true)),
            "window_minimized"
        );
        assert_eq!(
            refusal(click_target_visible(false, false)),
            "point_outside_window"
        );
        click_allowed(0x10, Some(0x10), Some(0x10)).unwrap();
        assert_eq!(
            refusal(click_allowed(0x10, Some(0x20), Some(0x10))),
            "not_foreground"
        );
        assert_eq!(
            refusal(click_allowed(0x10, None, Some(0x10))),
            "not_foreground"
        );
        assert_eq!(
            refusal(click_allowed(0x10, Some(0x10), Some(0x20))),
            "point_covered"
        );
        assert_eq!(
            refusal(click_allowed(0x10, Some(0x10), None)),
            "point_outside_window"
        );
    }

    #[test]
    fn foreground_measurements() {
        assert_eq!(focus_change(Some(1), Some(1)), Some(false));
        assert_eq!(focus_change(Some(1), Some(2)), Some(true));
        assert_eq!(focus_change(None, Some(2)), None);
        assert!(foreground_switched(7, Some(1), Some(7)));
        assert!(!foreground_switched(7, Some(7), Some(7)));
        assert!(!foreground_switched(7, Some(1), Some(1)));
        // Watched after the call only while the target could still come
        // forward.
        assert!(settle_needed(7, Some(1), Some(1)));
        assert!(settle_needed(7, None, None));
        assert!(!settle_needed(7, Some(7), Some(7)));
        assert!(!settle_needed(7, Some(1), Some(7)));
    }

    #[test]
    fn pressing_a_classic_win32_button_activates_its_window() {
        assert!(activates_window(ActionOp::Press, true, Some("Button")));
        assert!(activates_window(ActionOp::Press, true, Some("BUTTON")));
        // Only press, only the Win32 class, only with a window of its own
        // (a WPF Button is windowless and reports the class name "Button").
        assert!(!activates_window(ActionOp::Toggle, true, Some("Button")));
        assert!(!activates_window(ActionOp::Press, false, Some("Button")));
        assert!(!activates_window(
            ActionOp::Press,
            true,
            Some("WindowsForms10.BUTTON.app.0.1")
        ));
        assert!(!activates_window(ActionOp::Press, true, None));
        assert_eq!(
            element_foreground_ops(true, Some("Button"), true),
            ["press"]
        );
        assert!(element_foreground_ops(false, Some("Button"), true).is_empty());
        assert!(element_foreground_ops(true, Some("Edit"), true).is_empty());
        // A Win32 checkbox, radio button or group box: a Button window
        // without Invoke, where press fails for the missing pattern.
        assert!(element_foreground_ops(true, Some("Button"), false).is_empty());

        let error = activation_refused(ActionOp::Press, 4, "Button", 0x1A2B);
        assert_eq!(error.code, ErrorCode::FocusRequired);
        assert_eq!(error.details["reason"], "activates_window");
        assert_eq!(error.details["op"], "press");
        assert_eq!(error.details["needs_foreground"], true);
        assert_eq!(error.details["class_name"], "Button");
        assert_eq!(error.details["window"], "0x1A2B");
        assert!(error.message.contains("--allow-foreground"), "{error:?}");
    }

    #[test]
    fn select_picks_a_selectable_item_by_name() {
        let candidates = [
            ("Size".to_owned(), false),
            ("Small".to_owned(), true),
            (" Medium ".to_owned(), true),
            ("Medium".to_owned(), true),
            ("Large".to_owned(), false),
        ];
        assert_eq!(pick_option(&candidates, "Medium"), Ok(2));
        assert_eq!(pick_option(&candidates, " Small"), Ok(1));
        // Only items with SelectionItem count, and are listed once.
        assert_eq!(
            pick_option(&candidates, "Large"),
            Err(vec!["Small".to_owned(), "Medium".to_owned()])
        );
        assert_eq!(pick_option(&[], "x"), Err(Vec::new()));
        // An empty or blank value never picks an item without a name.
        let unnamed = [
            ("Small".to_owned(), true),
            ("".to_owned(), true),
            ("  ".to_owned(), true),
            ("Medium".to_owned(), true),
        ];
        for value in ["", "   "] {
            assert_eq!(
                pick_option(&unnamed, value),
                Err(vec!["Small".to_owned(), "Medium".to_owned()]),
                "{value:?}"
            );
        }
    }

    #[test]
    fn a_missing_option_lists_the_options_and_points_collapsed_boxes_to_show_menu() {
        let open = no_such_option(4, "Green", vec!["Red".into()], false);
        assert_eq!(open.code, ErrorCode::AdapterFailed);
        assert_eq!(open.details["reason"], "no_such_option");
        assert_eq!(open.details["options"], json!(["Red"]));
        assert!(open.details.get("hint").is_none(), "{open:?}");
        let collapsed = no_such_option(8, "Green", Vec::new(), true);
        assert_eq!(collapsed.details["reason"], "no_such_option");
        let hint = collapsed.details["hint"].as_str().unwrap();
        assert!(hint.contains("show-menu"), "{hint}");
        assert!(
            collapsed.message.contains("show-menu"),
            "{}",
            collapsed.message
        );
    }

    #[test]
    fn only_a_missing_pattern_lets_set_value_try_another() {
        use hresult::*;
        assert!(is_pattern_missing(&pattern_missing(
            ActionOp::SetValue,
            "Value",
            3
        )));
        assert!(is_pattern_missing(&uia_failure(UIA_E_NOTSUPPORTED, "x")));
        assert!(!is_pattern_missing(&uia_failure(
            UIA_E_ELEMENTNOTAVAILABLE,
            "x"
        )));
        assert!(!is_pattern_missing(&uia_failure(UIA_E_TIMEOUT, "x")));
        assert!(!is_pattern_missing(&uia_failure(-1, "x")));
    }

    #[test]
    fn range_steps_stay_in_bounds_and_odd_ranges_are_refused() {
        assert_eq!(
            range_step(5.0, Some(2.0), Some(0.0), Some(10.0), true, 1).unwrap(),
            7.0
        );
        assert_eq!(
            range_step(9.5, Some(2.0), Some(0.0), Some(10.0), true, 1).unwrap(),
            10.0
        );
        assert_eq!(
            range_step(0.5, None, Some(0.0), Some(10.0), false, 1).unwrap(),
            0.0
        );
        // No usable step: 1. Unreported bounds are open.
        assert_eq!(
            range_step(5.0, Some(f64::NAN), None, None, true, 1).unwrap(),
            6.0
        );
        assert_eq!(
            range_step(5.0, Some(-3.0), None, None, false, 1).unwrap(),
            4.0
        );
        for (current, min, max) in [
            (5.0, Some(10.0), Some(0.0)),
            (5.0, Some(f64::NAN), Some(10.0)),
            (5.0, Some(0.0), Some(f64::INFINITY)),
            (f64::NAN, Some(0.0), Some(10.0)),
        ] {
            let error = range_step(current, None, min, max, true, 4).unwrap_err();
            assert_eq!(error.code, ErrorCode::AdapterFailed, "{min:?} {max:?}");
            assert_eq!(error.details["reason"], "invalid_range");
        }
    }

    #[test]
    fn image_sizes_are_checked_before_allocating() {
        assert_eq!(bgra_len(3, 2), Some(24));
        assert_eq!(bgra_len(0, 2), None);
        assert_eq!(bgra_len(3, -1), None);
        assert_eq!(bgra_len(i32::MIN, 2), None);
        assert_eq!(bgra_len(i32::MAX, i32::MAX), None);
    }

    #[test]
    fn shots_refuse_minimized_and_empty_windows_and_spot_black_images() {
        check_shot_window(false, 10, 10, false).unwrap();
        let error = check_shot_window(true, 10, 10, false).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);
        assert_eq!(error.details["reason"], "window_minimized");
        let local = check_shot_window(false, 0, 10, false).unwrap_err();
        assert_eq!(local.details["reason"], "zero_size");
        assert_eq!(local.details["remote_session"], false);
        assert!(!local.message.contains("remote"), "{}", local.message);
        let remote = check_shot_window(false, 0, 0, true).unwrap_err();
        assert_eq!(remote.details["reason"], "zero_size");
        assert_eq!(remote.details["remote_session"], true);
        assert!(
            remote.message.contains("remote desktop"),
            "{}",
            remote.message
        );
        assert!(all_black(&[0, 0, 0, 255, 0, 0, 0, 0]));
        assert!(!all_black(&[0, 0, 1, 255]));
        let notes = shot_notes(
            ShotMethod::ScreenCrop,
            4,
            3,
            144,
            &["print_window: black".into()],
        );
        assert_eq!(notes["method"], "screen_crop");
        assert_eq!(notes["scale"], 1.5);
    }
}
