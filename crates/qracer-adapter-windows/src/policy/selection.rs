use super::*;

/// The value one step (`step`, else 1) up or down from `current`, kept
/// inside the bounds the provider reports; a bound it does not report is
/// open. A provider whose numbers make no range (not finite, or minimum
/// above maximum) is refused instead of guessed at.
pub fn range_step(
    current: f64,
    step: Option<f64>,
    minimum: Option<f64>,
    maximum: Option<f64>,
    up: bool,
    element: u32,
) -> Result<f64, Error> {
    let step = step.filter(|s| s.is_finite() && *s > 0.0).unwrap_or(1.0);
    let (min, max) = (minimum.unwrap_or(f64::MIN), maximum.unwrap_or(f64::MAX));
    if !current.is_finite() || !min.is_finite() || !max.is_finite() || min > max {
        return Err(Error::adapter_failed(format!(
            "e{element} reports no usable range (value {current}, minimum {min}, maximum {max});              nothing was changed"
        ))
        .with_details(json!({
            "reason": "invalid_range",
            "value": current,
            "minimum": minimum,
            "maximum": maximum,
        })));
    }
    let target = if up { current + step } else { current - step };
    Ok(target.clamp(min, max))
}

/// How many descendants `select` looks at.
pub const MAX_SELECT_CANDIDATES: i32 = 2000;

/// `select --value`: the first selectable candidate (`(name, has
/// SelectionItem)`, in tree order) whose trimmed name is `value`; else the
/// names of the selectable ones (at most 50), for the error. An empty or
/// blank value names nothing: it never picks an item without a name.
pub fn pick_option(candidates: &[(String, bool)], value: &str) -> Result<usize, Vec<String>> {
    let wanted = value.trim();
    if !wanted.is_empty()
        && let Some(index) = candidates
            .iter()
            .position(|(name, selectable)| *selectable && name.trim() == wanted)
    {
        return Ok(index);
    }
    let mut options: Vec<String> = Vec::new();
    for (name, selectable) in candidates {
        let name = name.trim();
        if *selectable && !name.is_empty() && !options.iter().any(|o| o == name) {
            options.push(name.to_owned());
            if options.len() == 50 {
                break;
            }
        }
    }
    Err(options)
}

/// No selectable item named `value` below element `element`. A collapsed
/// expandable element (a combo box) lists its items only while it is
/// open, so the hint says how to get there.
pub fn no_such_option(element: u32, value: &str, options: Vec<String>, collapsed: bool) -> Error {
    let mut details = json!({"reason": "no_such_option", "options": options});
    if collapsed {
        details["hint"] = json!(
            "a collapsed combo box lists its items only while it is open: use show-menu on \
             it, snapshot, then select again on it or on the list that holds the items"
        );
    }
    Error::adapter_failed(format!(
        "select: no selectable item named {value:?} below e{element}{}",
        if collapsed {
            " (it is collapsed: show-menu first)"
        } else {
            ""
        }
    ))
    .with_details(details)
}
