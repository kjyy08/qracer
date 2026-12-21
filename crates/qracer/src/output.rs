//! Printing results as text or as the `{"ok":..,"data"|"error":..}` JSON envelope.

use qracer_core::Error;
use qracer_core::protocol::Warning;
use serde::Serialize;
use serde_json::json;

pub struct Output {
    json: bool,
}

impl Output {
    pub fn new(json: bool) -> Self {
        Output { json }
    }

    pub fn is_json(&self) -> bool {
        self.json
    }

    /// Prints `data` (JSON mode) or the result of `text` (text mode). Returns exit code 0.
    pub fn success<T: Serialize>(&self, data: &T, text: impl FnOnce() -> String) -> i32 {
        let data = serde_json::to_value(data).expect("results serialize");
        if self.json {
            println!("{}", json!({"ok": true, "data": data}));
        } else {
            let text = text();
            if !text.is_empty() {
                println!("{}", text.trim_end());
            }
            let warnings: Vec<Warning> =
                serde_json::from_value(data["warnings"].clone()).unwrap_or_default();
            for warning in warnings {
                eprintln!(
                    "warning[{}]: {} (hint: {})",
                    warning.code,
                    warning.message,
                    warning.hint.as_deref().unwrap_or("-"),
                );
            }
        }
        0
    }

    /// Prints `error` and returns its exit code.
    pub fn failure(&self, error: &Error) -> i32 {
        if self.json {
            println!("{}", json!({"ok": false, "error": error}));
        } else {
            eprintln!("error[{}]: {}", error.code, error.message);
            if let Some(details) = error.details.as_object()
                && !details.is_empty()
            {
                eprintln!("details: {}", error.details);
            }
        }
        error.code.exit_code()
    }
}
