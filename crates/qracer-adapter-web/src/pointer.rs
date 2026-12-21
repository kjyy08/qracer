use qracer_core::adapter::{ActionOp, Bounds, ScrollBy, WindowPoint};
use qracer_core::{Error, Result};
use serde_json::{Value, json};

pub const DRAG_STEPS: u32 = 8;
pub const APPROACH_STEPS: u32 = 12;
pub const PAGE_FRACTION: f64 = 0.9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Left,
    Right,
}

impl Button {
    fn name(self) -> &'static str {
        match self {
            Button::Left => "left",
            Button::Right => "right",
        }
    }

    fn mask(self) -> u32 {
        match self {
            Button::Left => 1,
            Button::Right => 2,
        }
    }
}

fn moved(at: WindowPoint, held: Option<Button>) -> Value {
    json!({
        "type": "mouseMoved",
        "x": at.x,
        "y": at.y,
        "button": held.map_or("none", Button::name),
        "buttons": held.map_or(0, Button::mask),
    })
}

fn press(kind: &str, at: WindowPoint, button: Button, count: u32) -> Value {
    json!({
        "type": kind,
        "x": at.x,
        "y": at.y,
        "button": button.name(),
        "buttons": if kind == "mousePressed" { button.mask() } else { 0 },
        "clickCount": count,
    })
}

fn clicks(at: WindowPoint, button: Button, count: u32) -> Vec<Value> {
    let mut events = vec![moved(at, None)];
    for n in 1..=count.max(1) {
        events.push(press("mousePressed", at, button, n));
        events.push(press("mouseReleased", at, button, n));
    }
    events
}

pub fn scroll_delta(scroll: Option<ScrollBy>, viewport: &Bounds) -> (f64, f64) {
    match scroll {
        Some(ScrollBy::Delta { dx, dy }) => (dx, dy),
        Some(ScrollBy::Pages(pages)) => (0.0, pages * viewport.h * PAGE_FRACTION),
        None => (0.0, viewport.h * PAGE_FRACTION),
    }
}

pub fn events(
    op: ActionOp,
    at: WindowPoint,
    to: Option<WindowPoint>,
    scroll: Option<ScrollBy>,
    viewport: &Bounds,
) -> Result<Vec<Value>> {
    Ok(match op {
        ActionOp::Click => clicks(at, Button::Left, 1),
        ActionOp::DoubleClick => clicks(at, Button::Left, 2),
        ActionOp::RightClick => clicks(at, Button::Right, 1),
        ActionOp::Hover => vec![moved(at, None)],
        ActionOp::Drag => {
            let to = to.ok_or_else(|| {
                Error::invalid_args("drag needs --to, a point of the same screenshot")
            })?;
            let mut events = vec![moved(at, None), press("mousePressed", at, Button::Left, 1)];
            for step in 1..=DRAG_STEPS {
                let t = f64::from(step) / f64::from(DRAG_STEPS);
                let along = WindowPoint {
                    x: at.x + (to.x - at.x) * t,
                    y: at.y + (to.y - at.y) * t,
                };
                events.push(moved(along, Some(Button::Left)));
            }
            events.push(press("mouseReleased", to, Button::Left, 1));
            events
        }
        ActionOp::Scroll => {
            let (dx, dy) = scroll_delta(scroll, viewport);
            vec![
                moved(at, None),
                json!({"type": "mouseWheel", "x": at.x, "y": at.y, "deltaX": dx, "deltaY": dy}),
            ]
        }
        other => {
            return Err(Error::adapter_failed(format!(
                "internal: {} is not a pointer action",
                other.as_str()
            )));
        }
    })
}

/// Moves from the last pointer position toward `at`, as a hand would make
/// them; one move when there is no last position.
pub fn approach(from: Option<WindowPoint>, at: WindowPoint) -> Vec<Value> {
    let Some(from) = from else {
        return vec![moved(at, None)];
    };
    let distance = (at.x - from.x).hypot(at.y - from.y);
    let steps = ((distance / 40.0).ceil() as u32).clamp(1, APPROACH_STEPS);
    (1..=steps)
        .map(|step| {
            let t = f64::from(step) / f64::from(steps);
            let t = t * t * (3.0 - 2.0 * t);
            moved(
                WindowPoint {
                    x: from.x + (at.x - from.x) * t,
                    y: from.y + (at.y - from.y) * t,
                },
                None,
            )
        })
        .collect()
}

pub fn outside(viewport: &Bounds, points: &[WindowPoint]) -> Option<WindowPoint> {
    let area = Bounds {
        x: 0.0,
        y: 0.0,
        w: viewport.w,
        h: viewport.h,
    };
    points.iter().copied().find(|p| !area.contains(*p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_human_approach_moves_toward_the_point_and_ends_on_it() {
        let moves = approach(Some(at(0.0, 0.0)), at(400.0, 300.0));
        assert_eq!(moves.len(), APPROACH_STEPS as usize);
        assert!(
            moves
                .iter()
                .all(|m| m["type"] == "mouseMoved" && m["buttons"] == 0)
        );
        let last = moves.last().unwrap();
        assert_eq!(
            (last["x"].as_f64(), last["y"].as_f64()),
            (Some(400.0), Some(300.0))
        );
        let xs: Vec<f64> = moves.iter().map(|m| m["x"].as_f64().unwrap()).collect();
        assert!(xs.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(approach(None, at(5.0, 6.0)).len(), 1);
        assert_eq!(approach(Some(at(5.0, 6.0)), at(5.0, 6.0)).len(), 1);
    }

    const VIEW: Bounds = Bounds {
        x: 0.0,
        y: 100.0,
        w: 800.0,
        h: 600.0,
    };

    fn at(x: f64, y: f64) -> WindowPoint {
        WindowPoint { x, y }
    }

    fn kinds(events: &[Value]) -> Vec<&str> {
        events.iter().map(|e| e["type"].as_str().unwrap()).collect()
    }

    #[test]
    fn clicks_press_and_release_with_rising_click_counts() {
        let double = events(ActionOp::DoubleClick, at(5.0, 6.0), None, None, &VIEW).unwrap();
        assert_eq!(
            kinds(&double),
            [
                "mouseMoved",
                "mousePressed",
                "mouseReleased",
                "mousePressed",
                "mouseReleased"
            ]
        );
        assert_eq!(double[3]["clickCount"], 2);
        assert_eq!(double[1]["buttons"], 1);
        assert_eq!(double[2]["buttons"], 0);
        let right = events(ActionOp::RightClick, at(5.0, 6.0), None, None, &VIEW).unwrap();
        assert_eq!(right[1]["button"], "right");
        assert_eq!(right[1]["buttons"], 2);
        let hover = events(ActionOp::Hover, at(5.0, 6.0), None, None, &VIEW).unwrap();
        assert_eq!(kinds(&hover), ["mouseMoved"]);
        assert_eq!(hover[0]["button"], "none");
    }

    #[test]
    fn drags_move_in_steps_with_the_button_held() {
        assert!(events(ActionOp::Drag, at(0.0, 0.0), None, None, &VIEW).is_err());
        let drag = events(
            ActionOp::Drag,
            at(10.0, 10.0),
            Some(at(90.0, 50.0)),
            None,
            &VIEW,
        )
        .unwrap();
        assert_eq!(drag.len(), 2 + DRAG_STEPS as usize + 1);
        assert_eq!(drag[2]["buttons"], 1);
        assert_eq!(drag[2]["x"], 20.0);
        let last = drag.last().unwrap();
        assert_eq!(
            (last["type"].as_str(), last["x"].as_f64()),
            (Some("mouseReleased"), Some(90.0))
        );
    }

    #[test]
    fn scrolls_by_delta_or_by_pages_of_the_viewport() {
        assert_eq!(
            scroll_delta(Some(ScrollBy::Delta { dx: 3.0, dy: -40.0 }), &VIEW),
            (3.0, -40.0)
        );
        assert_eq!(
            scroll_delta(Some(ScrollBy::Pages(2.0)), &VIEW),
            (0.0, 1080.0)
        );
        assert_eq!(scroll_delta(None, &VIEW), (0.0, 540.0));
        let wheel = events(ActionOp::Scroll, at(1.0, 2.0), None, None, &VIEW).unwrap();
        assert_eq!(wheel[1]["type"], "mouseWheel");
        assert_eq!(wheel[1]["deltaY"], 540.0);
        assert!(events(ActionOp::Press, at(1.0, 2.0), None, None, &VIEW).is_err());
    }

    #[test]
    fn points_are_checked_against_the_viewport_size_not_its_scroll_offset() {
        assert_eq!(outside(&VIEW, &[at(0.0, 0.0), at(799.0, 599.0)]), None);
        assert_eq!(
            outside(&VIEW, &[at(1.0, 1.0), at(800.0, 10.0)]),
            Some(at(800.0, 10.0))
        );
        assert_eq!(outside(&VIEW, &[at(-1.0, 10.0)]), Some(at(-1.0, 10.0)));
    }
}
