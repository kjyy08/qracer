use std::collections::BTreeMap;
use std::time::Duration;

use qracer_core::adapter::{
    ActRequest, ActTarget, ActionOp, Bounds, InputMode, ScrollBy, WindowPoint,
};
use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};

pub struct Step {
    pub events: Vec<Value>,
    pub delay_ms: u64,
}

pub struct Plan {
    pub steps: Vec<Step>,
    pub releases: Vec<Value>,
}

pub fn key(code: &str, down: bool) -> Value {
    json!({"type":"key", "data":{"down":down, "key":{"type":"qcode", "data":code}}})
}

fn button(code: &str, down: bool) -> Value {
    json!({"type":"btn", "data":{"down":down, "button":code}})
}

fn position(point: WindowPoint, bounds: Bounds) -> Result<Vec<Value>> {
    if !point.x.is_finite() || !point.y.is_finite() || !bounds.contains(point) {
        return Err(Error::invalid_args(
            "point must be inside the latest guest screenshot",
        ));
    }
    Ok([("x", point.x, bounds.w), ("y", point.y, bounds.h)].into_iter()
        .map(|(axis, value, size)| json!({"type":"abs", "data":{"axis":axis, "value":(value * 32767.0 / (size - 1.0)).round().clamp(0.0, 32767.0) as u32}})).collect())
}

impl Plan {
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(15)
            + Duration::from_millis(self.steps.iter().map(|step| step.delay_ms).sum())
    }

    fn push(&mut self, events: Vec<Value>, delay_ms: u64) {
        self.steps.push(Step { events, delay_ms });
    }

    fn stroke(&mut self, keys: &[String]) {
        let up: Vec<_> = keys.iter().rev().map(|code| key(code, false)).collect();
        self.releases.extend(up.clone());
        self.push(keys.iter().map(|code| key(code, true)).collect(), 30);
        self.push(up, 15);
    }

    pub fn new(req: &ActRequest, bounds: Bounds, previous: Option<WindowPoint>) -> Result<Self> {
        if req.input != InputMode::Human {
            return Err(Error::new(
                ErrorCode::Unsupported,
                "VM adapter only provides virtual hardware human input",
            ));
        }
        let mut plan = Self {
            steps: Vec::new(),
            releases: Vec::new(),
        };
        if req.op.takes_point() {
            let ActTarget::Point { point } = req.target else {
                return Err(Error::invalid_args(
                    "VM pointer input requires --at from a guest screenshot",
                ));
            };
            if point.window.moved_from(&bounds, 0.0) {
                return Err(Error::new(
                    ErrorCode::StaleRef,
                    "guest display size changed; take another shot",
                )
                .with_details(json!({"reason":"window_moved"})));
            }
            let point = WindowPoint {
                x: point.x,
                y: point.y,
            };
            position(point, bounds)?;
            let start = previous.unwrap_or(point);
            for n in 1..=8 {
                let t = f64::from(n) / 8.0;
                plan.push(
                    position(
                        WindowPoint {
                            x: start.x + (point.x - start.x) * t,
                            y: start.y + (point.y - start.y) * t,
                        },
                        bounds,
                    )?,
                    12,
                );
            }
            match req.op {
                ActionOp::Hover => {}
                ActionOp::Click | ActionOp::DoubleClick | ActionOp::RightClick => {
                    let code = if req.op == ActionOp::RightClick {
                        "right"
                    } else {
                        "left"
                    };
                    plan.releases.push(button(code, false));
                    for _ in 0..if req.op == ActionOp::DoubleClick {
                        2
                    } else {
                        1
                    } {
                        plan.push(vec![button(code, true)], 30);
                        plan.push(vec![button(code, false)], 80);
                    }
                }
                ActionOp::Drag => {
                    let to = req.to.ok_or_else(|| {
                        Error::invalid_args("drag requires --to inside the same guest screenshot")
                    })?;
                    position(to, bounds)?;
                    plan.releases.push(button("left", false));
                    plan.push(vec![button("left", true)], 80);
                    for n in 1..=16 {
                        let t = f64::from(n) / 16.0;
                        plan.push(
                            position(
                                WindowPoint {
                                    x: point.x + (to.x - point.x) * t,
                                    y: point.y + (to.y - point.y) * t,
                                },
                                bounds,
                            )?,
                            20,
                        );
                    }
                    plan.push(vec![button("left", false)], 0);
                }
                ActionOp::Scroll => {
                    let (dx, dy) = match req.scroll {
                        Some(ScrollBy::Delta { dx, dy }) => (dx, dy),
                        Some(ScrollBy::Pages(n)) => (0.0, n * bounds.h),
                        None => {
                            return Err(Error::invalid_args("scroll requires --delta or --pages"));
                        }
                    };
                    if !dx.is_finite() || !dy.is_finite() || dx.abs().max(dy.abs()) > 4800.0 {
                        return Err(Error::invalid_args(
                            "VM scroll is limited to 4800 pixels per axis",
                        ));
                    }
                    for (amount, negative, positive) in [
                        (dx, "wheel-left", "wheel-right"),
                        (dy, "wheel-up", "wheel-down"),
                    ] {
                        let code = if amount < 0.0 { negative } else { positive };
                        if amount != 0.0 {
                            plan.releases.push(button(code, false));
                        }
                        for _ in 0..(amount.abs() / 120.0).ceil() as u32 {
                            plan.push(vec![button(code, true), button(code, false)], 20);
                        }
                    }
                }
                _ => unreachable!(),
            }
        } else {
            if req.element()? != 1 {
                return Err(Error::new(
                    ErrorCode::StaleRef,
                    "VM exposes only the guest desktop root",
                ));
            }
            let text = req
                .value
                .as_deref()
                .ok_or_else(|| Error::invalid_args("VM keyboard input needs --value"))?;
            match req.op {
                ActionOp::Key => plan.stroke(&chord(text)?),
                ActionOp::TypeText => {
                    if text.len() > 256 {
                        return Err(Error::invalid_args(
                            "VM type-text is limited to 256 ASCII bytes",
                        ));
                    }
                    let strokes = text.chars().map(character).collect::<Result<Vec<_>>>()?;
                    for keys in strokes {
                        plan.stroke(&keys);
                    }
                }
                _ => {
                    return Err(Error::new(
                        ErrorCode::Unsupported,
                        "VM action has no virtual hardware input route",
                    ));
                }
            }
        }
        let mut unique = BTreeMap::new();
        for event in plan.releases {
            unique.insert(event.to_string(), event);
        }
        plan.releases = unique.into_values().collect();
        Ok(plan)
    }
}

fn character(c: char) -> Result<Vec<String>> {
    let plain = "abcdefghijklmnopqrstuvwxyz0123456789-=[];'`,./\\ \n\t";
    let codes = [
        "minus",
        "equal",
        "bracket_left",
        "bracket_right",
        "semicolon",
        "apostrophe",
        "grave_accent",
        "comma",
        "dot",
        "slash",
        "backslash",
        "spc",
        "ret",
        "tab",
    ];
    let specials = "-=[];'`,./\\ \n\t";
    let shifted = "_+{}:\"~<>?|";
    let base = "-=[];'`,./\\";
    let mut result = Vec::new();
    let raw = if c.is_ascii_uppercase() {
        result.push("shift".to_owned());
        c.to_ascii_lowercase()
    } else if let Some(i) = shifted.chars().position(|x| x == c) {
        result.push("shift".to_owned());
        base.chars().nth(i).unwrap()
    } else if let Some(i) = "!@#$%^&*()".chars().position(|x| x == c) {
        result.push("shift".to_owned());
        "1234567890".chars().nth(i).unwrap()
    } else {
        c
    };
    if !plain.contains(raw) {
        return Err(Error::new(
            ErrorCode::Unsupported,
            "VM type-text supports US-layout ASCII only; Unicode and IME text require guest-side support",
        ));
    }
    let code = specials
        .chars()
        .position(|x| x == raw)
        .map_or_else(|| raw.to_string(), |i| codes[i].to_owned());
    result.push(code);
    Ok(result)
}

fn chord(text: &str) -> Result<Vec<String>> {
    let parts: Vec<_> = text.split('+').collect();
    if parts.is_empty() || parts.len() > 5 {
        return Err(Error::invalid_args(
            "VM key needs up to four modifiers and one key",
        ));
    }
    let mut keys = Vec::new();
    for modifier in &parts[..parts.len() - 1] {
        let code = match modifier.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => "ctrl",
            "shift" => "shift",
            "alt" | "option" => "alt",
            "win" | "super" | "meta" | "cmd" | "command" => "meta_l",
            _ => {
                return Err(Error::invalid_args(format!(
                    "unknown VM key modifier {modifier:?}"
                )));
            }
        }
        .to_owned();
        if keys.contains(&code) {
            return Err(Error::invalid_args("duplicate VM key modifier"));
        }
        keys.push(code);
    }
    let last = parts.last().unwrap().to_ascii_lowercase();
    let code = match last.as_str() {
        "return" | "enter" => "ret",
        "escape" | "esc" => "esc",
        "space" => "spc",
        "tab" => "tab",
        "backspace" => "backspace",
        "delete" => "delete",
        "home" => "home",
        "end" => "end",
        "pageup" => "pgup",
        "pagedown" => "pgdn",
        "left" | "arrowleft" => "left",
        "right" | "arrowright" => "right",
        "up" | "arrowup" => "up",
        "down" | "arrowdown" => "down",
        other if other.len() == 1 && other.bytes().all(|c| c.is_ascii_alphanumeric()) => other,
        other
            if other
                .strip_prefix('f')
                .and_then(|n| n.parse::<u8>().ok())
                .is_some_and(|n| (1..=12).contains(&n)) =>
        {
            other
        }
        _ => return Err(Error::invalid_args(format!("unsupported VM key {last:?}"))),
    };
    keys.push(code.to_owned());
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn us_text_has_explicit_shift_and_rejects_unicode_before_dispatch() {
        assert_eq!(character('A').unwrap(), ["shift", "a"]);
        assert_eq!(character('?').unwrap(), ["shift", "slash"]);
        assert_eq!(character('\n').unwrap(), ["ret"]);
        assert!(character('한').is_err());
        assert!(character('\0').is_err());
        assert_eq!(chord("Ctrl+Shift+Left").unwrap(), ["ctrl", "shift", "left"]);
        assert_eq!(chord("Alt+Tab").unwrap(), ["alt", "tab"]);
        assert_eq!(chord("Win+R").unwrap(), ["meta_l", "r"]);
        assert!(chord("Ctrl+Ctrl+A").is_err());
        assert!(chord("Ctrl+").is_err());
    }
}
