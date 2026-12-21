use crate::{toolkit::Toolkit, visibility};
use qracer_core::adapter::{ActionOp, Bounds, ShotPointTarget, WindowPoint};

/// Upper bound for configurable `cursor_travel_ms`.
pub const MAX_CURSOR_TRAVEL_MS: u64 = 1_000;
/// Default upper bound for distance-scaled virtual pointer travel (single
/// source of truth shared between `pointer_plan` and `overlay`).
pub const DEFAULT_MAX_TRAVEL: std::time::Duration = std::time::Duration::from_millis(280);

/// Validates an explicit move duration (in ms) parsed from the cursor overlay
/// wire protocol (`0..=MAX_CURSOR_TRAVEL_MS`).
pub fn parse_move_duration_ms(millis: u64) -> Option<std::time::Duration> {
    (millis <= MAX_CURSOR_TRAVEL_MS).then(|| std::time::Duration::from_millis(millis))
}

/// Distance-scaled pointer travel duration (90–280 ms by default), bounded by
/// an optional `limit_ms` cap (`Some(0)` disables travel wait while the caller
/// still sends the final `mouseMoved` event).
pub fn bounded_travel_duration(
    from: (f64, f64),
    to: (f64, f64),
    limit_ms: Option<u64>,
) -> std::time::Duration {
    if limit_ms == Some(0) {
        return std::time::Duration::ZERO;
    }
    let distance = (to.0 - from.0).hypot(to.1 - from.1);
    if distance < 0.5 {
        return std::time::Duration::ZERO;
    }
    let base = std::time::Duration::from_secs_f64(
        (0.09 + distance / 2400.0).min(DEFAULT_MAX_TRAVEL.as_secs_f64()),
    );
    match limit_ms {
        Some(ms) => base.min(std::time::Duration::from_millis(ms)),
        None => base,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PointerOptions {
    pub flags: u64,
    pub duration: std::time::Duration,
}

impl Default for PointerOptions {
    fn default() -> Self {
        Self {
            flags: 0,
            duration: std::time::Duration::from_millis(150),
        }
    }
}

impl PointerOptions {
    pub fn release_wait(self, toolkit: Toolkit, op: ActionOp) -> std::time::Duration {
        if toolkit == Toolkit::Flutter
            && self.flags != 0
            && matches!(op, ActionOp::Drag | ActionOp::Hover)
        {
            std::time::Duration::from_millis(80)
        } else {
            std::time::Duration::ZERO
        }
    }

    pub fn parse(value: Option<&str>) -> qracer_core::Result<Self> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Options {
            #[serde(default)]
            modifiers: Vec<String>,
            duration_ms: Option<u64>,
        }
        let Some(value) = value else {
            return Ok(Self::default());
        };
        let options: Options = serde_json::from_str(value).map_err(|e| {
            qracer_core::Error::invalid_args(format!(
                "pointer --value needs a JSON object with modifiers and optional duration_ms: {e}"
            ))
        })?;
        let duration = options.duration_ms.unwrap_or(150);
        if !(16..=5000).contains(&duration) {
            return Err(qracer_core::Error::invalid_args(
                "duration_ms must be between 16 and 5000",
            ));
        }
        let mut flags = 0;
        for name in options.modifiers {
            flags |= crate::keys::modifier(&name).ok_or_else(|| {
                qracer_core::Error::invalid_args(format!("unknown pointer modifier {name:?}"))
            })?;
        }
        Ok(Self {
            flags: crate::keys::sided_flags(flags),
            duration: std::time::Duration::from_millis(duration),
        })
    }
}

pub fn shot_geometry_changed(current: Bounds, point: ShotPointTarget) -> bool {
    let mut previous = point.window;
    if point.window_id.is_some() {
        previous.x = current.x;
        previous.y = current.y;
    }
    current.moved_from(&previous, 1.0)
}

pub fn renderer_geometry(
    window: Bounds,
    content: Bounds,
    pixels: (u32, u32),
) -> Option<(f64, Bounds)> {
    if content.w <= 0.0 || content.h <= 0.0 || pixels.0 == 0 || pixels.1 == 0 {
        return None;
    }
    let scale = f64::from(pixels.0) / content.w;
    let height = f64::from(pixels.1) / content.h;
    let region = Bounds {
        x: content.x - window.x,
        y: content.y - window.y,
        w: content.w,
        h: content.h,
    };
    if !scale.is_finite()
        || !(0.25..=4.0).contains(&scale)
        || (scale - height).abs() > 1.0 / content.w.max(content.h)
        || region.x < 0.0
        || region.y < 0.0
        || region.x + region.w > window.w + 1.0
        || region.y + region.h > window.h + 1.0
    {
        return None;
    }
    Some((scale, region))
}

pub fn translate_point(source: &Bounds, destination: &Bounds, point: WindowPoint) -> WindowPoint {
    let global = visibility::global_point(source, point);
    WindowPoint {
        x: global.x - destination.x,
        y: global.y - destination.y,
    }
}

pub struct PointerPlan {
    pub outside: Vec<WindowPoint>,
    pub keying_click: bool,
    pub activation: bool,
}

impl PointerPlan {
    pub fn for_coverage(mut self, covered: bool) -> Self {
        self.keying_click &= !covered;
        self
    }

    pub fn invalid_point(window: &Bounds, points: &[WindowPoint]) -> Option<WindowPoint> {
        let area = Bounds {
            x: 0.0,
            y: 0.0,
            w: window.w,
            h: window.h,
        };
        points.iter().copied().find(|point| !area.contains(*point))
    }
    pub fn refuses_offscreen(&self, toolkit: Toolkit) -> bool {
        !self.outside.is_empty() && toolkit.pauses_when_occluded()
    }

    pub fn new(
        window: &Bounds,
        points: &[WindowPoint],
        screens: &[Bounds],
        toolkit: Toolkit,
        key_window: bool,
        app_active: bool,
    ) -> Self {
        Self {
            outside: points
                .iter()
                .map(|point| visibility::global_point(window, *point))
                .filter(|point| !visibility::on_display(*point, screens))
                .collect(),
            keying_click: toolkit.needs_keying_click(key_window, app_active),
            activation: toolkit.needs_synthetic_activation(app_active),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_settle_is_bounded_and_does_not_change_unmodified_or_appkit_input() {
        let options = PointerOptions {
            flags: crate::keys::flag::COMMAND,
            ..PointerOptions::default()
        };
        for op in [ActionOp::Drag, ActionOp::Hover] {
            assert_eq!(options.release_wait(Toolkit::Flutter, op).as_millis(), 80);
        }
        assert_eq!(
            options.release_wait(Toolkit::AppKit, ActionOp::Drag),
            std::time::Duration::ZERO
        );
        assert_eq!(
            options.release_wait(Toolkit::Flutter, ActionOp::Click),
            std::time::Duration::ZERO
        );
        assert_eq!(
            PointerOptions::default().release_wait(Toolkit::Flutter, ActionOp::Drag),
            std::time::Duration::ZERO
        );
    }

    #[test]
    fn renderer_mapping_keeps_the_titlebar_offset_and_rejects_subtrees() {
        let window = Bounds {
            x: -400.0,
            y: 80.0,
            w: 800.0,
            h: 632.0,
        };
        let content = Bounds {
            y: 112.0,
            h: 600.0,
            ..window
        };
        let (scale, region) = renderer_geometry(window, content, (1600, 1200)).unwrap();
        assert_eq!(scale, 2.0);
        assert_eq!(region.y, 32.0);
        assert!(renderer_geometry(window, content, (320, 100)).is_none());
        assert!(
            renderer_geometry(
                window,
                Bounds {
                    x: -401.0,
                    ..content
                },
                (800, 600)
            )
            .is_none()
        );
    }

    #[test]
    fn pointer_options_reject_unknown_fields_and_bound_input_duration() {
        let options = PointerOptions::parse(Some(
            r#"{"modifiers":["ShiftRight","CmdLeft"],"duration_ms":1200}"#,
        ))
        .unwrap();
        assert_eq!(
            options.flags,
            crate::keys::flag::SHIFT | 0x4 | crate::keys::flag::COMMAND | 0x8
        );
        assert_eq!(options.duration.as_millis(), 1200);
        for value in [
            r#"{"duration_ms":0}"#,
            r#"{"duration_ms":5001}"#,
            r#"{"modifiers":["Hyper"]}"#,
            r#"{"activate":true}"#,
        ] {
            assert!(PointerOptions::parse(Some(value)).is_err(), "{value}");
        }
    }

    #[test]
    fn a_window_id_allows_translation_but_a_resize_invalidates_the_point() {
        let point = ShotPointTarget {
            x: 20.0,
            y: 30.0,
            window: Bounds {
                x: 26.0,
                y: 60.0,
                w: 800.0,
                h: 632.0,
            },
            window_id: Some(17),
        };
        let moved = Bounds {
            x: -720.0,
            y: -100.0,
            ..point.window
        };
        assert!(!shot_geometry_changed(moved, point));
        let resized = Bounds { w: 940.0, ..moved };
        assert!(shot_geometry_changed(resized, point));
        assert!(shot_geometry_changed(
            moved,
            ShotPointTarget {
                window_id: None,
                ..point
            }
        ));
    }

    #[test]
    fn drag_endpoints_use_the_hit_windows_local_coordinates() {
        let source = Bounds {
            x: -900.0,
            y: 80.0,
            w: 800.0,
            h: 600.0,
        };
        let child = Bounds {
            x: -760.0,
            y: 140.0,
            w: 400.0,
            h: 300.0,
        };
        let start = WindowPoint { x: 160.0, y: 90.0 };
        let end = WindowPoint { x: 300.0, y: 200.0 };
        assert_eq!(
            translate_point(&source, &child, start),
            WindowPoint { x: 20.0, y: 30.0 }
        );
        assert_eq!(
            translate_point(&source, &child, end),
            WindowPoint { x: 160.0, y: 140.0 }
        );
        assert_eq!(translate_point(&source, &source, start), start);
        assert_eq!(translate_point(&source, &source, end), end);
    }

    /// Harm if it fails: background Flutter plans an extra keying click whose
    /// second mouse-down raises the window above the owner's frontmost window.
    #[test]
    fn covered_flutter_keeps_internal_activation_without_extra_clicks() {
        for covered in [false, true] {
            for key in [false, true] {
                let plan =
                    PointerPlan::new(&Bounds::default(), &[], &[], Toolkit::Flutter, key, false)
                        .for_coverage(covered);
                assert!(plan.activation);
                assert!(!plan.keying_click);
            }
        }
        let native = PointerPlan::new(&Bounds::default(), &[], &[], Toolkit::AppKit, false, false)
            .for_coverage(true);
        assert!(!native.activation);
    }

    /// Harm if it fails: a click on a Flutter or Electron app that is already
    /// frontmost ends with a synthetic deactivation, the app believes it is
    /// inactive although it is in front, and its next click only keys the window.
    #[test]
    fn synthetic_activation_is_planned_only_for_an_app_that_is_not_frontmost() {
        for toolkit in [
            Toolkit::Flutter,
            Toolkit::Electron,
            Toolkit::Chromium,
            Toolkit::AppKit,
        ] {
            for key in [false, true] {
                for active in [false, true] {
                    let plan = PointerPlan::new(&Bounds::default(), &[], &[], toolkit, key, active);
                    assert_eq!(
                        plan.activation,
                        toolkit.synthetic_activation() && !active,
                        "{toolkit:?} key={key} active={active}"
                    );
                }
            }
        }
    }

    /// Harm if it fails: background Flutter schedules a keying click (which
    /// raises Z-order), or frontmost non-key Flutter loses its keying click.
    #[test]
    fn flutter_keying_is_only_used_for_a_frontmost_non_key_window() {
        for (key, active, expected) in [
            (false, false, false),
            (false, true, true),
            (true, false, false),
            (true, true, false),
        ] {
            let plan =
                PointerPlan::new(&Bounds::default(), &[], &[], Toolkit::Flutter, key, active);
            assert_eq!(plan.keying_click, expected);
        }
    }

    #[test]
    fn bounded_travel_duration_supports_zero_capped_and_default_easing() {
        let default_far = bounded_travel_duration((0.0, 0.0), (1000.0, 0.0), None);
        assert_eq!(default_far, std::time::Duration::from_millis(280));
        let default_same = bounded_travel_duration((10.0, 10.0), (10.0, 10.0), None);
        assert_eq!(default_same, std::time::Duration::ZERO);
        let zero = bounded_travel_duration((0.0, 0.0), (1000.0, 0.0), Some(0));
        assert_eq!(zero, std::time::Duration::ZERO);
        let capped = bounded_travel_duration((0.0, 0.0), (1000.0, 0.0), Some(45));
        assert_eq!(capped, std::time::Duration::from_millis(45));
        let short_uncapped = bounded_travel_duration((0.0, 0.0), (24.0, 0.0), Some(200));
        assert_eq!(short_uncapped, std::time::Duration::from_millis(100));
        assert_eq!(DEFAULT_MAX_TRAVEL, std::time::Duration::from_millis(280));
        assert_eq!(parse_move_duration_ms(0), Some(std::time::Duration::ZERO));
        assert_eq!(
            parse_move_duration_ms(45),
            Some(std::time::Duration::from_millis(45))
        );
        assert_eq!(
            parse_move_duration_ms(MAX_CURSOR_TRAVEL_MS),
            Some(std::time::Duration::from_millis(MAX_CURSOR_TRAVEL_MS))
        );
        assert_eq!(parse_move_duration_ms(MAX_CURSOR_TRAVEL_MS + 1), None);
    }
}

#[derive(serde::Serialize)]
pub struct PointerDetail {
    pub ax_main: bool,
    pub key_window: bool,
    pub app_active: bool,
    pub keying_click: bool,
    #[serde(rename = "synthetic_activation")]
    pub activation: bool,
    pub window_number: isize,
    pub window_hit: Option<serde_json::Value>,
    pub events: Vec<serde_json::Value>,
}
