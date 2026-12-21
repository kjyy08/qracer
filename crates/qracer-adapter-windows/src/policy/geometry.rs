use super::*;

pub const DRAG_STEPS: i32 = 8;
pub const WHEEL_DELTA: f64 = 120.0;
pub const POINTS_PER_NOTCH: f64 = 48.0;
pub const PAGE_FRACTION: f64 = 0.9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseStep {
    Move { x: i32, y: i32 },
    Down(MouseButton),
    Up(MouseButton),
    Wheel { horizontal: bool, amount: i32 },
}

pub type Frame = (i32, i32, i32, i32);

pub fn frame_bounds((left, top, right, bottom): Frame) -> Bounds {
    Bounds {
        x: f64::from(left),
        y: f64::from(top),
        w: f64::from(right - left),
        h: f64::from(bottom - top),
    }
}

pub fn to_screen(
    (left, top, right, bottom): Frame,
    point: WindowPoint,
) -> Result<(i32, i32), Error> {
    let area = Bounds {
        x: 0.0,
        y: 0.0,
        w: f64::from(right - left),
        h: f64::from(bottom - top),
    };
    if !area.contains(point) {
        return Err(click_refused(
            "point_outside_window",
            format!(
                "({}, {}) is outside the window ({} x {} pixels)",
                point.x, point.y, area.w, area.h
            ),
        ));
    }
    Ok((left + point.x.floor() as i32, top + point.y.floor() as i32))
}

pub fn inside((left, top, right, bottom): Frame, (x, y): (i32, i32)) -> bool {
    x >= left && x < right && y >= top && y < bottom
}

pub fn wheel_amounts(scroll: Option<ScrollBy>, window_height: f64) -> (i32, i32) {
    let (dx, dy) = match scroll {
        Some(ScrollBy::Delta { dx, dy }) => (dx, dy),
        Some(ScrollBy::Pages(pages)) => (0.0, pages * window_height * PAGE_FRACTION),
        None => (0.0, window_height * PAGE_FRACTION),
    };
    let units = |points: f64| (points / POINTS_PER_NOTCH * WHEEL_DELTA).round() as i32;
    (units(dx), -units(dy))
}

pub fn pointer_steps(
    op: ActionOp,
    at: (i32, i32),
    to: Option<(i32, i32)>,
    wheel: (i32, i32),
) -> Result<Vec<MouseStep>, Error> {
    let to_move = |(x, y): (i32, i32)| MouseStep::Move { x, y };
    let clicks = |button, count: usize| {
        let mut steps = vec![to_move(at)];
        for _ in 0..count {
            steps.push(MouseStep::Down(button));
            steps.push(MouseStep::Up(button));
        }
        steps
    };
    Ok(match op {
        ActionOp::Click => clicks(MouseButton::Left, 1),
        ActionOp::DoubleClick => clicks(MouseButton::Left, 2),
        ActionOp::RightClick => clicks(MouseButton::Right, 1),
        ActionOp::Drag => {
            let end = to.ok_or_else(|| {
                Error::invalid_args("drag needs --to, a point of the same screenshot")
            })?;
            let mut steps = vec![to_move(at), MouseStep::Down(MouseButton::Left)];
            for step in 1..=DRAG_STEPS {
                steps.push(to_move((
                    at.0 + (end.0 - at.0) * step / DRAG_STEPS,
                    at.1 + (end.1 - at.1) * step / DRAG_STEPS,
                )));
            }
            steps.push(MouseStep::Up(MouseButton::Left));
            steps
        }
        ActionOp::Scroll => {
            let mut steps = vec![to_move(at)];
            if wheel.1 != 0 {
                steps.push(MouseStep::Wheel {
                    horizontal: false,
                    amount: wheel.1,
                });
            }
            if wheel.0 != 0 {
                steps.push(MouseStep::Wheel {
                    horizontal: true,
                    amount: wheel.0,
                });
            }
            steps
        }
        other => {
            return Err(Error::adapter_failed(format!(
                "internal: {} is not a pointer action",
                other.as_str()
            )));
        }
    })
}

pub fn landing_points(steps: &[MouseStep]) -> Vec<(i32, i32)> {
    let mut at = None;
    let mut points = Vec::new();
    for step in steps {
        match *step {
            MouseStep::Move { x, y } => at = Some((x, y)),
            MouseStep::Down(_) | MouseStep::Up(_) | MouseStep::Wheel { .. } => {
                if let Some(point) = at
                    && !points.contains(&point)
                {
                    points.push(point);
                }
            }
        }
    }
    points
}

pub fn absolute((x, y): (i32, i32), (left, top, width, height): Frame) -> (i32, i32) {
    let scale = |offset: i32, size: i32| {
        ((i64::from(offset) * 65_535) / i64::from((size - 1).max(1))) as i32
    };
    (scale(x - left, width), scale(y - top, height))
}
