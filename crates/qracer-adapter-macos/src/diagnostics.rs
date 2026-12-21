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
        if note["stale"] == true {
            warnings.push(
                Warning::new(
                    WarningCode::ObservationStale,
                    "the window is fully covered and may have stopped drawing; the tree, screenshots and effects may be stale",
                )
                .with_hint("retry observation when the window is drawing")
                .with_details(note.clone()),
            );
        }
    }
    warnings
}
