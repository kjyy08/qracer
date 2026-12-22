use qracer_core::protocol::{Warning, WarningCode};
use qracer_core::session::SessionId;
use serde_json::Value;

pub fn warnings_of(diagnostics: &Value, _session: &SessionId) -> Vec<Warning> {
    let mut warnings = Vec::new();
    for note in diagnostics["notes"].as_array().into_iter().flatten() {
        if note["capture_route"]["system_recording_indicator"] == true {
            warnings.push(Warning::new(WarningCode::ScreenRecordingIndicator,
                "macOS displays a screen-recording indicator in the menu bar for this explicit system capture")
                .with_details(note["capture_route"].clone()));
        }
        if let Some(layers) = note.get("window_layers") {
            warnings.push(
                Warning::new(
                    WarningCode::WindowLayers,
                    "the window capture omits overlapping windows of the same process",
                )
                .with_details(layers.clone())
                .with_hint("inspect the popup window separately before choosing screenshot points"),
            );
        }
        if let Some(reason) = note.get("tree_collapsed") {
            warnings.push(
                Warning::new(
                    WarningCode::TreeCollapsed,
                    "the app's accessibility tree does not match its window; refs may be missing or point elsewhere",
                )
                .with_reason(reason.clone())
                .with_hint("use an app-internal `qracer shot` for visual evidence; renderer pixels must not be reused as native window coordinates")
                .with_details(note.clone()),
            );
        }
        if let Some(reason) = note.get("tree_shrunk") {
            warnings.push(
                Warning::new(
                    WarningCode::TreeShrunk,
                    "the tree has 40-50% of the nodes it had recently in the same window, with almost no new labels; part of the tree may be missing",
                )
                .with_reason(reason.clone())
                .with_field(
                    "window_size_changed",
                    note.get("window_size_changed").cloned().unwrap_or(Value::Null),
                )
                .with_hint("snapshot again after a moment; if the count stays low, check with `qracer shot`")
                .with_details(note.clone()),
            );
        }
        if note.get("text_values_unverified").is_some() {
            warnings.push(
                Warning::new(
                    WarningCode::TextValuesUnverified,
                    "the values of some text fields were not confirmed to be the app's and were left out, or the tree lacks the fields altogether",
                )
                .with_hint("judge the field by `qracer shot`; without the app's capture_endpoint only the field with the accessibility focus is known")
                .with_details(note.clone()),
            );
        }
        if matches!(
            note["unproven"].as_str(),
            Some("accessibility_tree_differs" | "app_semantics_unavailable")
        ) {
            warnings.push(
                Warning::new(
                    WarningCode::ObservationStale,
                    "the accessibility tree was not confirmed to show what the app's own semantics hold; it may be from an earlier screen",
                )
                .with_hint("snapshot again; if it stays so, judge by `qracer shot`, which shows the app's picture")
                .with_details(note.clone()),
            );
        } else if note["stale"] == true {
            warnings.push(
                Warning::new(
                    WarningCode::ObservationStale,
                    "the window is fully covered and was not proven to draw a new frame; the tree, screenshots and effects may be stale",
                )
                .with_hint("see details.unproven; give the app's capture_endpoint rather than uncovering the window")
                .with_details(note.clone()),
            );
        }
    }
    warnings
}
